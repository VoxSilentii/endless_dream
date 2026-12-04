//! Компактная панель управления из трея.
//!
//! Одиночный клик по иконке открывает небольшое frameless-окно поверх
//! остальных: название текущего трека и кнопки Prev / Play-Pause / Next.
//! Главное окно при этом не разворачивается — это делает двойной клик.
//!
//! Панель — deferred-viewport egui, а не второй экземпляр приложения:
//! тот же `egui::Context`, та же очередь `TrayRequest`, никакой синхронизации
//! между процессами.
//!
//! Вся графика (фон, звёзды, планета, рамка и кнопки) рисуется
//! в компактный пиксельный буфер 192×69 и показывается текстурой с
//! `TextureOptions::NEAREST` — то есть честными квадратными пикселями без
//! сглаживания. Буфер пересобирается только при смене состояния
//! (play/pause, наведение, нажатие), а не каждый кадр.
//! Текст остаётся обычным egui-текстом.
//!
//! Снаружи карточки ничего не видно: окно обрезается по её ступенчатому
//! контуру через `SetWindowRgn`, потому что альфа окна на Windows не всегда
//! композитится. Позиция задаётся окну один раз при открытии, дальше его
//! двигает система — поэтому перетаскивание не дёргается.

use super::MusicPlayerApp;
use crate::audio::{AudioCommand, AudioState};
use crate::i18n::tr;
use crate::{TrayRequest, TrayRequests, enqueue_tray_request, get_wake_ctx};
use eframe::egui;
use std::sync::{Arc, Mutex};

// ============================================================
// Тема: размеры (в пикселях арта) и палитра
// ============================================================

/// 192×69 даёт пропорции около 2.78:1, как в выбранном референсе.
/// Каждый пиксель арта выводится в 2 логических точки.
const ART_SCALE: f32 = 2.0;
const ART_W: usize = 192;
const ART_H: usize = 69;

/// Основная широкая карточка. Правая часть планеты рисуется ВНУТРИ этой
/// области и обрезается по её скруглённому контуру.
const CARD: (i32, i32, i32, i32) = (4, 4, 188, 53);
const CARD_RADIUS: i32 = 11;

/// Внешний силуэт свечения основной панели.
const HALO: (i32, i32, i32, i32) = (1, 1, 191, 56);
const HALO_RADIUS: i32 = 14;

/// Нижняя панель управления — широкая скруглённая капсула, слегка
/// выступающая из нижней границы основной карточки.
const PLATE: (i32, i32, i32, i32) = (49, 40, 139, 68);
const PLATE_RADIUS: i32 = 9;

/// Кнопки имеют отдельные квадратные корпуса; центральная чуть крупнее.
const PREV: (i32, i32, i32, i32) = (54, 43, 76, 64);
const PLAY: (i32, i32, i32, i32) = (82, 42, 107, 65);
const NEXT: (i32, i32, i32, i32) = (113, 43, 135, 64);

/// Compact volume slider in the lower-left free area of the main card.
const VOLUME_HIT: (i32, i32, i32, i32) = (17, 40, 46, 53);

/// Пиксельная дорожка ползунка громкости: left, top, right.
const VOLUME_TRACK: (i32, i32, i32) = (19, 46, 43);

/// Большая луна сдвинута к правому краю: внутри карточки видно только
/// левую часть диска (примерно 55%), остальное обрезается скруглённой
/// формой основной панели; отдельного выступа окна нет.
const PLANET_CX: i32 = 184;
const PLANET_CY: i32 = 29;
const PLANET_R: i32 = 34;

const PANEL_WIDTH: f32 = ART_W as f32 * ART_SCALE;
const PANEL_HEIGHT: f32 = ART_H as f32 * ART_SCALE;
const PANEL_GAP: f32 = 4.0;

type Rgb = (u8, u8, u8);

/// HWND окна панели. Нужен, чтобы синхронно спрятать панель по ПКМ ещё до
/// того, как tray-icon покажет нативное меню: панель всегда поверх окон и
/// иначе перекрыла бы меню.
#[cfg(target_os = "windows")]
static PANEL_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// HWND текущего foreground-окна. Нужен, чтобы отличить «панель открыли, но
/// активировать не смогли» от реального перехода пользователя в другое окно.
#[cfg(target_os = "windows")]
fn foreground_hwnd() -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    unsafe { GetForegroundWindow() as isize }
}

#[cfg(not(target_os = "windows"))]
fn foreground_hwnd() -> isize {
    0
}

/// Прячет окно панели прямо сейчас, не дожидаясь следующего кадра egui.
///
/// Right-click по иконке трея открывает нативное меню в том же обработчике,
/// раньше чем UI-поток успеет обработать запрос. Поэтому панель убираем
/// синхронно на уровне Win32; состояние панели затем закроет `HidePanel`.
#[cfg(target_os = "windows")]
pub(crate) fn hide_tray_panel_window_now() {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindow, SW_HIDE, ShowWindow};

    let raw = PANEL_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let hwnd = raw as windows_sys::Win32::Foundation::HWND;
    unsafe {
        if IsWindow(hwnd) != 0 {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn hide_tray_panel_window_now() {}

// Точная холодная палитра понравившегося варианта: Midnight Indigo + Lavender.
const BG_TOP: Rgb = (12, 14, 33);
const BG_MID: Rgb = (10, 12, 29);
const BG_BOTTOM: Rgb = (7, 8, 20);
const GLOW_VIOLET: Rgb = (37, 35, 91);

// Рамка: тонкая лавандовая линия и мягкое внешнее свечение.
const OUTER_LINE: Rgb = (45, 43, 111);
const INNER_LINE: Rgb = (111, 105, 218);
const INNER_LINE_BRIGHT: Rgb = (145, 139, 244);
const INNER_LINE_DIM: Rgb = (74, 70, 165);
const CORNER_GLOW: Rgb = (194, 190, 255);

// Цвета поверхности заданы локальной семиступенчатой палитрой в paint_planet().

// Панель транспорта.
const PLATE_TOP: Rgb = (22, 23, 57);
const PLATE_BOTTOM: Rgb = (9, 10, 27);
const PLATE_EDGE: Rgb = (82, 77, 181);
const PLATE_HI: Rgb = (139, 132, 239);

// Кнопки.
const BTN_FILL: Rgb = (37, 39, 99);
const BTN_FILL_HOVER: Rgb = (54, 54, 133);
const BTN_FILL_DOWN: Rgb = (23, 24, 66);
const BTN_LINE: Rgb = (83, 83, 178);
const BTN_LINE_HOVER: Rgb = (129, 123, 231);
const PLAY_FILL_TOP: Rgb = (83, 79, 190);
const PLAY_FILL_BOTTOM: Rgb = (105, 99, 221);
const PLAY_FILL_HOVER_TOP: Rgb = (111, 104, 225);
const PLAY_FILL_HOVER_BOTTOM: Rgb = (143, 136, 246);
const PLAY_FILL_DOWN: Rgb = (58, 54, 151);
const PLAY_LINE: Rgb = (190, 185, 255);
const ICON_WHITE: Rgb = (247, 246, 255);
const ICON_SOFT: Rgb = (211, 208, 255);

// Текст.
const TEXT_STYLE: egui::Color32 = egui::Color32::from_rgb(245, 244, 250);
const ARTIST_STYLE: egui::Color32 = egui::Color32::from_rgb(119, 123, 177);

// ============================================================
// Состояние
// ============================================================

/// Состояние панели, общее для UI-потока и callback'а viewport'а.
#[derive(Default)]
pub(crate) struct TrayPanelState {
    /// Открыта ли панель. UI-поток ставит `true` при клике по трею,
    /// callback — `false`, когда панель теряет фокус или нажат Escape.
    pub open: bool,
    /// Панель уже получала фокус. Нужен, чтобы не закрыть её в первом кадре,
    /// когда окно ещё не успело забрать фокус.
    pub focused: bool,
    /// Панель хотя бы раз реально получала фокус. В отличие от `focused`,
    /// не сбрасывается между кадрами: именно по нему отличаем «фокус ещё не
    /// приходил» от «фокус был и потерян».
    saw_focus: bool,
    /// HWND окна, активного до открытия панели. Если панель не получила
    /// фокус, foreground, оставшийся этим же окном, не считается уходом.
    open_foreground: isize,
    /// Сколько подряд проверок foreground показали «чужое» окно. Переход
    /// подтверждается двумя проверками, чтобы не закрыть панель на
    /// транзитном мерцании активации.
    foreground_outside_streak: u8,
    /// Счётчик времени после открытия: растёт на каждом тике проверки
    /// foreground (около 200 мс). Первые тики не дают закрыть панель.
    settle_frames: u8,
    /// Панель перетаскивали мышью: тогда при открытии позиция берётся из
    /// сохранения, а не пересчитывается по иконке трея.
    pub moved: bool,
    /// Позиция уже применена при создании окна. После этого `with_position`
    /// не передаём: иначе каждый кадр перебивал бы системное перетаскивание.
    pub positioned: bool,
    /// Окно уже обрезано по контуру карточки. Сбрасывается при открытии:
    /// после закрытия egui создаёт окно заново.
    shaped: bool,
    pub pos: egui::Pos2,
    pub title: String,
    pub artist: String,
    pub is_playing: bool,
    /// Текущая громкость (0.0..=1.0), синхронизируется с главным окном.
    pub volume: f32,
    /// Канал аудиопотока. Панель применяет громкость напрямую, не дожидаясь
    /// пробуждения главного окна: иначе при перетаскивании ползунка звук
    /// менялся бы только после отпускания.
    pub(crate) audio: Option<std::sync::mpsc::Sender<AudioCommand>>,
    /// Готовая пиксельная текстура панели и ключ состояния, для которого она
    /// собрана. Пересобирается только при смене ключа.
    texture: Option<egui::TextureHandle>,
    texture_key: (bool, Option<u8>, Option<u8>),
}

pub(crate) type TrayPanel = Arc<Mutex<TrayPanelState>>;

impl MusicPlayerApp {
    fn tray_panel_id() -> egui::ViewportId {
        egui::ViewportId::from_hash_of("endless_dream_tray_panel")
    }

    /// Просит закрыть панель. Сам viewport удалит egui на следующем проходе
    /// главного окна: `show_viewport_deferred` больше не будет вызван.
    pub(super) fn close_tray_panel(&self) {
        if let Some(mut state) = lock_or_log!(self.tray_panel, "состояние панели трея")
        {
            state.open = false;
        }
    }

    /// Открыта ли панель сейчас (в том числе закрыта ли она своим callback'ом).
    pub(super) fn tray_panel_open(&self) -> bool {
        lock_or_log!(self.tray_panel, "состояние панели трея").is_some_and(|state| state.open)
    }

    /// Страховка на случай, когда панель не получила фокус: раз в тик
    /// сравниваем foreground-окно с HWND панели. Вызывать только пока панель
    /// открыта — закрытая панель Win32 не опрашивает.
    pub(super) fn tray_panel_should_close_on_foreground(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            use std::sync::atomic::Ordering;
            use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

            let Some(mut state) = lock_or_log!(self.tray_panel, "состояние панели трея")
            else {
                return false;
            };
            // Окно ещё создаётся: первые тики после открытия (около 200 мс
            // каждый) не участвуют в проверке foreground.
            if !state.open {
                return false;
            }
            state.settle_frames = state.settle_frames.saturating_add(1);
            if state.settle_frames < 2 {
                return false;
            }

            let foreground = unsafe { GetForegroundWindow() } as isize;
            if foreground == 0 {
                return false;
            }
            let panel = PANEL_HWND.load(Ordering::Relaxed);
            if panel != 0 && foreground == panel {
                // Панель активна: фиксируем фокус и сбрасываем счётчик.
                state.saw_focus = true;
                state.foreground_outside_streak = 0;
                return false;
            }
            // Панель не получила фокус, а foreground остался тем же окном,
            // что было активно до открытия, — пользователь ещё никуда не ушёл.
            if !state.saw_focus && state.open_foreground != 0 && foreground == state.open_foreground
            {
                state.foreground_outside_streak = 0;
                return false;
            }
            // Переход подтверждаем двумя последовательными проверками (тик
            // 200 мс), чтобы не закрыть панель на транзитном мерцании.
            state.foreground_outside_streak = state.foreground_outside_streak.saturating_add(1);
            state.foreground_outside_streak >= 2
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    /// Пересчитывает позицию панели из физического прямоугольника иконки.
    ///
    /// Если платформа не отдала размер иконки (на некоторых Linux-треях
    /// прямоугольник пустой), показываем панель у правого нижнего угла
    /// монитора — как обычный flyout из системного трея.
    pub(super) fn open_tray_panel(&mut self, ctx: &egui::Context, x: f64, y: f64, w: f64, h: f64) {
        let ppp = ctx.pixels_per_point().max(0.5) as f64;
        let monitor = ctx.input(|i| i.viewport().monitor_size);

        let pos = if w <= 0.0 || h <= 0.0 {
            match monitor {
                Some(size) => egui::pos2(
                    (size.x - PANEL_WIDTH - 16.0).max(0.0),
                    (size.y - PANEL_HEIGHT - 48.0).max(0.0),
                ),
                None => egui::pos2(16.0, 16.0),
            }
        } else {
            let icon_right = ((x + w) / ppp) as f32;
            let icon_top = (y / ppp) as f32;
            let icon_bottom = ((y + h) / ppp) as f32;

            // Панель прижата правым краем к иконке трея.
            let mut pos = egui::pos2(
                icon_right - PANEL_WIDTH,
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
            pos
        };

        if let Some(mut state) = lock_or_log!(self.tray_panel, "состояние панели трея")
        {
            state.open = true;
            state.focused = false;
            state.saw_focus = false;
            state.open_foreground = foreground_hwnd();
            state.foreground_outside_streak = 0;
            state.settle_frames = 0;
            // Окно могло быть пересоздано — позицию нужно применить заново.
            state.positioned = false;
            // И контур окна тоже: при открытии egui создаёт новое окно.
            state.shaped = false;
            // Перетащенную позицию расчёт по иконке не перебивает.
            if !state.moved {
                state.pos = pos;
            }
        }
    }

    /// Синхронизирует пункт Play/Pause, подсказку иконки и содержимое панели
    /// с аудиосостоянием. Вызывается каждый тик; `Tray::update_status` сам
    /// отсекает повторы, а панель перерисовывается только при изменении.
    pub(super) fn sync_tray_status(&mut self, ctx: &egui::Context, audio_state: &AudioState) {
        let play_pause_text = if audio_state.is_playing {
            tr("Pause", "Пауза")
        } else {
            tr("Play", "Играть")
        };
        // Пока панель открыта, подсказка иконки не нужна: она всплывает над
        // иконкой трея — там же, где панель, — и перекрывает её верх. На время
        // показа панели очищаем текст, после закрытия возвращаем название.
        let tooltip = if self.tray_panel_open() {
            String::new()
        } else {
            self.current_track_label()
        };
        let (title, artist) = self.current_track_parts();

        if let Some(mut state) = lock_or_log!(self.tray_panel, "состояние панели трея")
            && state.open
            && (state.is_playing != audio_state.is_playing
                || state.title != title
                || state.artist != artist
                || (state.volume - self.volume).abs() > 0.001)
        {
            state.is_playing = audio_state.is_playing;
            state.title = title;
            state.artist = artist;
            state.volume = self.volume.clamp(0.0, 1.0);
            // Текст и иконка Play/Pause живут в текстуре и в тексте панели:
            // просим её перерисоваться, когда данные действительно изменились.
            ctx.request_repaint_of(Self::tray_panel_id());
        }

        if let Some(tray) = self.tray.as_mut() {
            // Подписи, зависящие только от языка. Метод сам сравнивает с
            // прошлым значением, поэтому syscall'ы только при смене EN/RU.
            tray.update_labels(
                tr("Show", "Показать"),
                tr("Next", "Следующий"),
                tr("Prev", "Предыдущий"),
                tr("Quit", "Выход"),
            );
            tray.update_status(play_pause_text, &tooltip);
        }
    }

    /// Название текущего трека и исполнитель для панели.
    fn current_track_parts(&self) -> (String, String) {
        match self.current_track.and_then(|index| self.tracks.get(index)) {
            Some(track) => (track.title.clone(), track.artist.clone()),
            None => (
                tr("Nothing playing", "Ничего не играет").to_owned(),
                String::new(),
            ),
        }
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

    /// Регистрирует deferred-viewport панели, пока она открыта.
    ///
    /// Вызывать нужно каждый проход: egui удаляет дочерний viewport,
    /// который не был обновлён в текущем кадре главного окна.
    pub(super) fn render_tray_panel(&mut self, ctx: &egui::Context) {
        let Some((open, pos, positioned)) = lock_or_log!(self.tray_panel, "состояние панели трея")
            .map(|state| (state.open, state.pos, state.positioned))
        else {
            return;
        };
        if !open {
            // Панель закрыли из главного окна: прячем её окно сразу, не
            // дожидаясь, пока egui удалит viewport на следующем проходе.
            // Иначе окно успевает мигнуть чёрным силуэтом.
            ctx.send_viewport_cmd_to(Self::tray_panel_id(), egui::ViewportCommand::Visible(false));
            return;
        }

        let panel = Arc::clone(&self.tray_panel);
        let requests = Arc::clone(&self.tray_requests);
        let wake = Arc::clone(&self.wake_ctx);

        let mut builder = egui::ViewportBuilder::default()
            .with_title("Endless Dream")
            .with_inner_size([PANEL_WIDTH, PANEL_HEIGHT])
            .with_decorations(false)
            .with_resizable(false)
            .with_taskbar(false)
            .with_close_button(false)
            .with_always_on_top()
            .with_transparent(true)
            // Фокус просим только при создании окна. Значение должно быть
            // одинаковым каждый кадр: egui на смену `active` пересоздаёт окно
            // (ViewportBuilder::patch), и панель мигала чёрным окном.
            .with_active(true);

        // Позицию задаём только один раз — при создании окна. Если передавать
        // её каждый кадр, `set_outer_position` будет возвращать окно назад
        // во время перетаскивания: отсюда были рывки и «залипания».
        if !positioned {
            builder = builder.with_position(pos);
        }

        ctx.show_viewport_deferred(Self::tray_panel_id(), builder, move |ui, _class| {
            draw_tray_panel(ui, &panel, &requests, &wake);
        });
    }
}

/// Отрисовка панели внутри её viewport'а.
///
/// Замыкание обязано быть `Send + Sync + 'static`, поэтому `self` здесь нет:
/// всё нужное приходит через общее состояние и очередь запросов.
fn draw_tray_panel(
    ui: &mut egui::Ui,
    panel: &TrayPanel,
    requests: &TrayRequests,
    wake: &Arc<Mutex<Option<egui::Context>>>,
) {
    let ctx = ui.ctx().clone();
    let focused = ctx.input(|i| i.viewport().focused);
    let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    let close_requested = ctx.input(|i| i.viewport().close_requested());

    let (is_playing, title, artist, volume, closed) = {
        let Some(mut state) = lock_or_log!(panel, "состояние панели трея")
        else {
            return;
        };
        // Главное окно уже закрыло панель — этот кадр не рисуем.
        if !state.open {
            return;
        }
        // Окно существует: builder больше не должен трогать позицию.
        state.positioned = true;
        // Первый кадр после открытия: обрезаем окно по контуру карточки,
        // чтобы по углам не проступал чёрный фон прозрачного окна.
        if !state.shaped {
            state.shaped = shape_panel_window(&ctx);
        }

        // Первые тики после открытия пропускаются: панель ещё создаётся и
        // может кратковременно отдать/потерять фокус.
        if focused == Some(true) {
            state.focused = true;
            state.saw_focus = true;
        }
        // Панель закрывается по потере фокуса (клик вне её), Escape и
        // системному закрытию окна.
        let mut close = escape || close_requested;
        if state.saw_focus && state.settle_frames >= 2 && focused == Some(false) {
            close = true;
        }
        if close {
            state.open = false;
        }

        (
            state.is_playing,
            state.title.clone(),
            state.artist.clone(),
            state.volume.clamp(0.0, 1.0),
            close,
        )
    };

    if closed {
        // Скрываем окно в этом же кадре. Иначе до следующего прохода главного
        // окна egui успевает очистить панель пустым цветом — остаётся
        // чёрный силуэт карточки.
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        // Просим главное окно перерисоваться: на следующем проходе оно
        // перестанет вызывать `show_viewport_deferred`, и egui удалит viewport.
        if let Some(root) = get_wake_ctx(wake) {
            root.request_repaint_of(egui::ViewportId::ROOT);
        }
    }

    let window = ui.max_rect();

    // Панель таскается мышью за любую свободную область. Кнопки добавляются
    // позже и перехватывают клик себе, поэтому за них окно не таскается.
    let drag = ui.interact(
        window,
        egui::Id::new("tray_panel_drag"),
        egui::Sense::drag(),
    );
    if drag.drag_started() {
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        if let Some(mut state) = lock_or_log!(panel, "состояние панели трея") {
            state.moved = true;
        }
    }
    // Пока окно тащат, позицию не трогаем: иначе расчёт позиции подрался бы
    // с системным перетаскиванием. После отпускания ОС уже поставила окно —
    // забираем его реальные координаты, чтобы запомнить в состоянии.
    if !drag.dragged()
        && let Some(rect) = ctx.input(|i| i.viewport().outer_rect)
        && let Some(mut state) = lock_or_log!(panel, "состояние панели трея")
    {
        state.pos = rect.min;
    }

    // Невидимые зоны нажатия кнопок совпадают с нарисованными пикселями.
    let prev = ui.interact(
        art_rect(PREV),
        egui::Id::new("tray_panel_prev"),
        egui::Sense::click(),
    );
    let play = ui.interact(
        art_rect(PLAY),
        egui::Id::new("tray_panel_play"),
        egui::Sense::click(),
    );
    let next = ui.interact(
        art_rect(NEXT),
        egui::Id::new("tray_panel_next"),
        egui::Sense::click(),
    );

    let hovered = if prev.hovered() {
        Some(0)
    } else if play.hovered() {
        Some(1)
    } else if next.hovered() {
        Some(2)
    } else {
        None
    };
    let pressed = if prev.is_pointer_button_down_on() {
        Some(0)
    } else if play.is_pointer_button_down_on() {
        Some(1)
    } else if next.is_pointer_button_down_on() {
        Some(2)
    } else {
        None
    };

    // Пиксельная текстура пересобирается только при смене состояния.
    let key = (is_playing, hovered, pressed);
    if let Some(texture) = ensure_texture(&ctx, panel, key) {
        ui.painter().image(
            texture.id(),
            window,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }

    paint_text(ui, &title, &artist);
    let (_volume_response, requested_volume) = volume_control(ui);
    let volume = if let Some(new_volume) = requested_volume {
        // Двигаем ползунок локально в этом же кадре и сразу применяем звук.
        // Главное окно во время перетаскивания может не успевать обрабатывать
        // очередь запросов, из-за чего громкость менялась бы только после
        // отпускания ползунка.
        if let Some(mut state) = lock_or_log!(panel, "состояние панели трея") {
            state.volume = new_volume;
            if let Some(audio) = state.audio.as_ref() {
                let _ = audio.send(AudioCommand::SetVolume(new_volume));
            }
        }
        ctx.request_repaint();
        // Запрос всё равно нужен: он синхронизирует громкость главного окна
        // (слайдер, сохранение состояния).
        enqueue_tray_request(requests, wake, TrayRequest::SetVolume(new_volume));
        new_volume
    } else {
        volume
    };
    paint_volume_overlay(ui, volume);

    for response in [&prev, &play, &next] {
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }

    if prev.clicked() {
        enqueue_tray_request(requests, wake, TrayRequest::Prev);
    }
    if play.clicked() {
        enqueue_tray_request(requests, wake, TrayRequest::PlayPause);
    }
    if next.clicked() {
        enqueue_tray_request(requests, wake, TrayRequest::Next);
    }
}

/// Зона взаимодействия с громкостью. Сам ползунок рисуется пиксельно
/// отдельным дешёвым оверлеем, а тут остаётся только невидимая область
/// клика/перетаскивания. Значение хранится в главном приложении: viewport
/// отправляет запрос, а не обращается к аудиодвижку напрямую.
fn volume_control(ui: &mut egui::Ui) -> (egui::Response, Option<f32>) {
    let hit_rect = art_rect(VOLUME_HIT);
    let response = ui.interact(
        hit_rect,
        egui::Id::new("tray_panel_volume"),
        egui::Sense::click_and_drag(),
    );

    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }
    let response = response.on_hover_text(tr(
        "Volume — drag the slider",
        "Громкость — перетащите ползунок",
    ));

    // Геометрия дорожки в пикселях арта — та же, что у нарисованного ползунка.
    let (track_left, track_right) = (VOLUME_TRACK.0 as f32, VOLUME_TRACK.2 as f32);
    let requested_volume = if (response.clicked() || response.dragged())
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let origin = ui.max_rect().min;
        let left = origin.x + track_left * ART_SCALE;
        let width = (track_right - track_left) * ART_SCALE;
        Some(((pointer.x - left) / width.max(1.0)).clamp(0.0, 1.0))
    } else {
        None
    };
    (response, requested_volume)
}

/// Пиксельный ползунок громкости в свободном нижнем левом углу карточки.
/// Статичная часть (динамик, волна, дорожка) живёт в текстуре, а заполнение
/// и бегунок рисуются поверх неё прямоугольниками по сетке арта. Так
/// перетаскивание не пересобирает текстуру и не лагает.
fn paint_volume_overlay(ui: &egui::Ui, volume: f32) {
    let origin = ui.max_rect().min;
    let p = |x: f32, y: f32| egui::pos2(origin.x + x * ART_SCALE, origin.y + y * ART_SCALE);
    let painter = ui.painter();
    let (left, top, right) = VOLUME_TRACK;
    let value = volume.clamp(0.0, 1.0);
    let filled = left + ((right - left) as f32 * value).round() as i32;

    // Заполнение дорожки.
    painter.rect_filled(
        egui::Rect::from_min_max(
            p(left as f32, top as f32),
            p((filled + 1) as f32, (top + 2) as f32),
        ),
        0.0,
        egui::Color32::from_rgb(133, 124, 235),
    );

    // Бегунок: 2 пикселя в ширину и 7 в высоту, чуть темнее снизу.
    let thumb_x = filled as f32;
    painter.rect_filled(
        egui::Rect::from_min_max(p(thumb_x, 44.0), p(thumb_x + 2.0, 49.0)),
        0.0,
        egui::Color32::from_rgb(211, 208, 255),
    );
    painter.rect_filled(
        egui::Rect::from_min_max(p(thumb_x, 49.0), p(thumb_x + 2.0, 51.0)),
        0.0,
        egui::Color32::from_rgb(160, 154, 240),
    );
}

/// Статичная пиксельная часть регулятора: динамик и незаполненная дорожка.
fn paint_volume_art(canvas: &mut Canvas) {
    let icon = (211, 208, 255);
    let icon_dim = (139, 133, 226);

    // Корпус динамика.
    for y in 46..=48 {
        for x in 9..=10 {
            canvas.put(x, y, icon);
        }
    }
    // Ступенчатый раструб.
    for (x0, x1, y) in [
        (10, 12, 45),
        (10, 13, 46),
        (10, 14, 47),
        (10, 13, 48),
        (10, 12, 49),
    ] {
        for x in x0..=x1 {
            canvas.put(x, y, icon);
        }
    }
    // Звуковая волна.
    canvas.put(15, 46, icon_dim);
    canvas.put(16, 47, icon_dim);
    canvas.put(15, 48, icon_dim);

    // Незаполненная дорожка.
    let (left, right) = (VOLUME_TRACK.0, VOLUME_TRACK.2);
    let top = VOLUME_TRACK.1;
    for y in top..=top + 1 {
        for x in left..=right {
            canvas.put(x, y, (37, 38, 86));
        }
    }
}

/// Обрезает окно панели по ступенчатому контуру карточки.
///
/// Альфа окна на Windows композитится не всегда, поэтому прозрачный фон по
/// углам превращался бы в чёрные квадраты. Регион строится по силуэту внешнего
/// свечения основной карточки и нижнего дока; планета остаётся внутри карточки.
///
/// Возвращает `true`, когда окно найдено и регион применён.
#[cfg(target_os = "windows")]
fn shape_panel_window(ctx: &egui::Context) -> bool {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        CombineRgn, CreateRectRgn, DeleteObject, RGN_OR, SetWindowRgn,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_STYLE, GetClientRect, GetWindowLongW, GetWindowTextW,
        GetWindowThreadProcessId, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SetWindowLongW, SetWindowPos, WS_CAPTION, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
        WS_SYSMENU, WS_THICKFRAME,
    };

    struct Finder {
        pid: u32,
        expected_width: i32,
        found: HWND,
    }

    /// Непрерывные отрезки силуэта в строке `y`: основная карточка с ореолом
    /// и нижняя панель. Планета не добавляет отдельный выступ — она клипуется
    /// по основной карточке.
    fn row_runs(y: i32, out: &mut Vec<(i32, i32)>) {
        out.clear();
        let mut start = None;
        for x in 0..ART_W as i32 {
            let on = in_round_rect(x, y, HALO, HALO_RADIUS) || in_plate_expanded(x, y, 2);
            match (on, start) {
                (true, None) => start = Some(x),
                (false, Some(lo)) => {
                    out.push((lo, x - 1));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(lo) = start {
            out.push((lo, ART_W as i32 - 1));
        }
    }

    unsafe extern "system" fn find_panel(hwnd: HWND, lparam: LPARAM) -> i32 {
        let finder = unsafe { &mut *(lparam as *mut Finder) };
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid != finder.pid {
            return 1;
        }
        let mut title = [0u16; 64];
        let len = unsafe { GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32) };
        if len <= 0 || String::from_utf16_lossy(&title[..len as usize]) != "Endless Dream" {
            return 1;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
            return 1;
        }
        if (rect.right - rect.left - finder.expected_width).abs() > 8 {
            return 1;
        }
        finder.found = hwnd;
        0 // нашли — останавливаем перебор
    }

    let expected_width = (PANEL_WIDTH * ctx.pixels_per_point()).round() as i32;
    if expected_width <= 0 {
        return false;
    }
    let mut finder = Finder {
        pid: unsafe { GetCurrentProcessId() },
        expected_width,
        found: std::ptr::null_mut(),
    };
    unsafe { EnumWindows(Some(find_panel), &mut finder as *mut Finder as LPARAM) };
    if finder.found.is_null() {
        return false;
    }
    // Запоминаем окно: по ПКМ его нужно спрятать синхронно, до показа меню.
    PANEL_HWND.store(finder.found as isize, std::sync::atomic::Ordering::Relaxed);

    // На части конфигураций eframe всё равно создаёт окно со стандартной
    // рамкой. Снимаем заголовок и кнопки напрямую через Win32, чтобы панель
    // из трея всегда оставалась без хрома.
    unsafe {
        let style = GetWindowLongW(finder.found, GWL_STYLE) as u32;
        let borderless =
            style & !(WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX);
        if borderless != style {
            SetWindowLongW(finder.found, GWL_STYLE, borderless as i32);
            SetWindowPos(
                finder.found,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    let scale = expected_width as f32 / ART_W as f32;
    let region = unsafe { CreateRectRgn(0, 0, 0, 0) };
    if region.is_null() {
        return false;
    }

    // Каждый непрерывный отрезок каждой строки — отдельный прямоугольник.
    // Так панель и планета остаются отдельными островами, а прозрачные
    // промежутки между ними не попадают в окно.
    let mut runs = Vec::new();
    for y in 0..ART_H as i32 {
        row_runs(y, &mut runs);
        let top = (y as f32 * scale).floor() as i32;
        let bottom = ((y + 1) as f32 * scale).ceil() as i32;
        for (lo, hi) in runs.iter().copied() {
            let row = unsafe {
                CreateRectRgn(
                    (lo as f32 * scale).floor() as i32,
                    top,
                    ((hi + 1) as f32 * scale).ceil() as i32,
                    bottom,
                )
            };
            if !row.is_null() {
                unsafe { CombineRgn(region, region, row, RGN_OR) };
                unsafe { DeleteObject(row) };
            }
        }
    }

    // При успехе система забирает регион себе, при ошибке — удаляем сами.
    if unsafe { SetWindowRgn(finder.found, region, 1) } == 0 {
        unsafe { DeleteObject(region) };
        return false;
    }
    true
}

#[cfg(not(target_os = "windows"))]
fn shape_panel_window(_ctx: &egui::Context) -> bool {
    true
}

/// Заголовок и исполнитель поверх пиксельного фона.
///
/// Текст — обычный моноширинный egui-шрифт; длинные названия обрезаются
/// многоточием. Координаты пересчитываются из пиксельной сетки арта.
fn paint_text(ui: &mut egui::Ui, title: &str, artist: &str) {
    // Текст стоит между звездой и планетой. Ширина рассчитана так, чтобы
    // длинные названия аккуратно обрезались до области перед планетой.
    let title_rect = egui::Rect::from_min_size(
        egui::pos2(46.0 * ART_SCALE, 13.5 * ART_SCALE),
        egui::vec2(101.0 * ART_SCALE, 12.5 * ART_SCALE),
    );
    // Мягкая фиолетовая тень: текст не теряется на звёздах.
    ui.put(
        title_rect.translate(egui::vec2(0.0, 1.0)),
        egui::Label::new(
            egui::RichText::new(title)
                .font(egui::FontId::monospace(18.0))
                .color(egui::Color32::from_rgba_unmultiplied(59, 58, 139, 140)),
        )
        .truncate(),
    );
    ui.put(
        title_rect,
        egui::Label::new(
            egui::RichText::new(title)
                .font(egui::FontId::monospace(18.0))
                .color(TEXT_STYLE),
        )
        .truncate(),
    );

    if !artist.is_empty() {
        let artist_rect = egui::Rect::from_min_size(
            egui::pos2(46.0 * ART_SCALE, 26.5 * ART_SCALE),
            egui::vec2(103.0 * ART_SCALE, 8.5 * ART_SCALE),
        );
        ui.put(
            artist_rect,
            egui::Label::new(
                egui::RichText::new(artist)
                    .font(egui::FontId::monospace(10.5))
                    .color(ARTIST_STYLE),
            )
            .truncate(),
        );
    }
}

fn art_rect(rect: (i32, i32, i32, i32)) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2(rect.0 as f32 * ART_SCALE, rect.1 as f32 * ART_SCALE),
        egui::pos2(rect.2 as f32 * ART_SCALE, rect.3 as f32 * ART_SCALE),
    )
}

/// Возвращает актуальную текстуру фона, пересобирая её при необходимости.
fn ensure_texture(
    ctx: &egui::Context,
    panel: &TrayPanel,
    key: (bool, Option<u8>, Option<u8>),
) -> Option<egui::TextureHandle> {
    let (cached, needs_update) = {
        let state = lock_or_log!(panel, "состояние панели трея")?;
        (
            state.texture.clone(),
            state.texture.is_none() || state.texture_key != key,
        )
    };

    if !needs_update {
        return cached;
    }

    let image = render_art(key.0, key.1, key.2);
    let texture = match cached {
        Some(mut texture) => {
            texture.set(image, egui::TextureOptions::NEAREST);
            texture
        }
        None => ctx.load_texture("tray_panel_art", image, egui::TextureOptions::NEAREST),
    };

    if let Some(mut state) = lock_or_log!(panel, "состояние панели трея") {
        state.texture = Some(texture.clone());
        state.texture_key = key;
    }
    Some(texture)
}

// ============================================================
// Пиксельный рендер
// ============================================================

fn render_art(is_playing: bool, hovered: Option<u8>, pressed: Option<u8>) -> egui::ColorImage {
    let mut canvas = Canvas::new(ART_W, ART_H);

    // Порядок важен: космос и планета находятся под рамкой, а нижняя
    // панель управления перекрывает нижнюю линию основной карточки.
    paint_background(&mut canvas);
    paint_planet(&mut canvas);
    paint_stars(&mut canvas);
    paint_large_star(&mut canvas);
    paint_stars_foreground(&mut canvas);
    paint_horizon_line(&mut canvas);
    paint_volume_art(&mut canvas);
    paint_card_border(&mut canvas);
    paint_control_panel(&mut canvas);
    paint_buttons(&mut canvas, is_playing, hovered, pressed);

    egui::ColorImage::new([ART_W, ART_H], canvas.px)
}

/// Чистая тёмная поверхность с очень слабой индиго-подсветкой справа.
/// Фон намеренно без шума, случайных точек и дизеринга.
fn paint_background(canvas: &mut Canvas) {
    let (x0, y0, x1, y1) = CARD;
    for y in y0..y1 {
        let t = (y - y0) as f32 / (y1 - y0 - 1).max(1) as f32;
        let base = if t < 0.58 {
            mix(BG_TOP, BG_MID, t / 0.58)
        } else {
            mix(BG_MID, BG_BOTTOM, (t - 0.58) / 0.42)
        };

        for x in x0..x1 {
            if !in_card(x, y) {
                continue;
            }
            let planet_glow =
                (1.0 - dist(x, y, PLANET_CX, PLANET_CY) / (PLANET_R as f32 + 14.0)).clamp(0.0, 1.0);
            let color = mix(base, GLOW_VIOLET, planet_glow * 0.20);
            canvas.put(x, y, color);
        }
    }
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let ch = |from: u8, to: u8| (from as f32 + (to as f32 - from as f32) * t).round() as u8;
    (ch(a.0, b.0), ch(a.1, b.1), ch(a.2, b.2))
}

/// Небольшой фиксированный набор звёзд. Никакой псевдослучайной россыпи:
/// расположение всегда одинаковое и не конкурирует с текстом.
fn paint_stars(canvas: &mut Canvas) {
    // Маленькие звёзды расставлены вручную, как в выбранном макете.
    const STARS: [(i32, i32, Rgb); 6] = [
        (13, 14, (100, 96, 207)),
        (43, 10, (111, 105, 218)),
        (121, 11, (111, 105, 218)),
        (151, 15, (100, 96, 207)),
        (13, 35, (83, 78, 177)),
        (43, 36, (83, 78, 177)),
    ];

    for (x, y, color) in STARS {
        if !star_forbidden(x, y) {
            canvas.put(x, y, color);
        }
    }
}

/// Несколько маленьких крестовых бликов разного размера.
fn paint_stars_foreground(canvas: &mut Canvas) {
    for (x, y, radius, color) in [
        (11, 28, 1, (110, 103, 220)),
        (37, 39, 1, (126, 119, 226)),
        (128, 12, 1, (104, 98, 207)),
    ] {
        if !star_forbidden(x, y) {
            sparkle(canvas, x, y, radius, color);
        }
    }
}

/// Едва заметная горизонтальная линия за док-панелью — деталь исходного макета.
fn paint_horizon_line(canvas: &mut Canvas) {
    let y = 40;
    let color = (35, 36, 78);
    for x in CARD.0 + 2..CARD.2 - 2 {
        if in_card(x, y) {
            canvas.blend(x, y, color, 0.46);
        }
    }
}

/// Планета рисуется только внутри основной карточки и не может образовать
/// отдельный выступ за пределами панели.
fn paint_planet(canvas: &mut Canvas) {
    // Hand-tuned procedural pixel-art terrain. The reference has a lit,
    // lavender upper-left limb and mottled, layered surface — not a smooth
    // gradient with evenly spaced crater dots.
    let halo_radius = PLANET_R + 6;

    for y in (PLANET_CY - halo_radius).max(CARD.1)..(PLANET_CY + halo_radius).min(CARD.3) {
        for x in (PLANET_CX - halo_radius).max(CARD.0)..CARD.2 {
            if !in_card(x, y) {
                continue;
            }
            let distance = dist(x, y, PLANET_CX, PLANET_CY);
            if distance < PLANET_R as f32 || distance >= halo_radius as f32 {
                continue;
            }
            let fade = (1.0 - (distance - PLANET_R as f32) / 6.0).clamp(0.0, 1.0);
            canvas.blend(x, y, (104, 96, 218), fade * 0.18);
        }
    }

    const SURFACE: [Rgb; 7] = [
        (25, 22, 70),
        (37, 31, 94),
        (51, 42, 123),
        (68, 56, 151),
        (88, 74, 177),
        (113, 99, 202),
        (143, 129, 229),
    ];
    const DEEP: Rgb = (28, 24, 76);
    const MID_RIDGE: Rgb = (125, 113, 213);
    const LIT_RIM: Rgb = (177, 169, 255);

    // Рисуем весь диск, а не только верхнюю половину. Скруглённая карточка
    // сама обрезает луну по своей форме.
    for y in (PLANET_CY - PLANET_R).max(CARD.1)..(PLANET_CY + PLANET_R + 1).min(CARD.3) {
        for x in (PLANET_CX - PLANET_R).max(CARD.0)..CARD.2 {
            if !in_card(x, y) {
                continue;
            }
            let dx = (x - PLANET_CX) as f32;
            let dy = (y - PLANET_CY) as f32;
            let distance = (dx * dx + dy * dy).sqrt();
            if distance > PLANET_R as f32 {
                continue;
            }

            let terrain = planet_height(dx, dy);
            // Approximate the terrain normal from the local height gradient.
            // This makes ridges and basins catch light instead of reading as
            // flat colored blobs.
            let slope_x = planet_height(dx + 1.0, dy) - planet_height(dx - 1.0, dy);
            let slope_y = planet_height(dx, dy + 1.0) - planet_height(dx, dy - 1.0);

            let nx = dx / PLANET_R as f32;
            let ny = dy / PLANET_R as f32;
            let directional = (-nx * 0.52 - ny * 0.85).clamp(-1.0, 1.0);
            let relief_light = -slope_x * 1.65 - slope_y * 1.25;
            let lighting = (directional + relief_light).clamp(-1.0, 1.0);

            // Quantized diffuse shading with height variation. It preserves
            // the hard pixels while providing much richer tonal structure.
            let tonal = (0.22 + lighting.max(0.0) * 0.57 + (terrain - 0.5) * 0.72).clamp(0.0, 1.0);
            let palette_index =
                ((tonal * (SURFACE.len() - 1) as f32).round() as usize).min(SURFACE.len() - 1);
            let mut color = SURFACE[palette_index];

            // Large dark maria and layered cloudy patches — deliberately
            // irregular rather than circular crater outlines.
            let flow_x = dx + dy * 0.28;
            let flow_y = dy - dx * 0.20;
            let maria = value_noise(flow_x * 0.18 + 7.0, flow_y * 0.16 - 12.0, 0xA341_316C);
            if maria < 0.30 && lighting < 0.78 {
                color = mix(color, DEEP, (0.30 - maria) * 0.72);
            } else if maria > 0.72 && lighting > 0.10 {
                color = mix(color, MID_RIDGE, (maria - 0.72) * 0.48);
            }

            // A few shallow impact basins, with broken rims and offset shadows.
            // They add lunar character without the old polka-dot appearance.
            for (ox, oy, rx, ry, depth) in [
                (-23.0_f32, -18.0, 4.0_f32, 3.1_f32, 0.30_f32),
                (-13.0, -25.0, 3.3, 2.8, 0.24),
                (-29.0, -7.0, 3.0, 3.6, 0.22),
                (-19.0, 3.0, 2.8, 2.4, 0.20),
                (-7.0, -13.0, 3.8, 2.2, 0.20),
            ] {
                let qx = (dx - ox) / rx;
                let qy = (dy - oy) / ry;
                let radial = (qx * qx + qy * qy).sqrt();
                let warp =
                    (value_noise((dx - ox) * 0.52 + 17.0, (dy - oy) * 0.52 - 9.0, 0xC801_3EA4)
                        - 0.5)
                        * 0.20;
                let crater = radial + warp;
                if crater < 0.72 {
                    color = mix(color, DEEP, (0.72 - crater) * depth);
                } else if crater < 1.02 && dx + dy < 0.0 {
                    color = mix(color, MID_RIDGE, (1.02 - crater) * depth * 0.40);
                }
            }

            // Small pixel clusters: dark chips and occasional lavender flakes.
            let flecks = value_noise(flow_x * 0.92 + 29.0, flow_y * 0.88 + 3.0, 0xAD90_7A2D);
            if flecks < 0.18 && lighting < 0.68 {
                color = mix(color, DEEP, (0.18 - flecks) * 1.8);
            } else if flecks > 0.84 && lighting > 0.16 {
                color = mix(color, (154, 145, 239), (flecks - 0.84) * 1.45);
            }

            // Bright crescent on the illuminated limb. The highlight is
            // strongest on the upper-left arc and fades naturally downwards.
            let limb = PLANET_R as f32 - distance;
            if lighting > -0.02 && limb < 4.6 {
                let edge = ((4.6 - limb) / 4.6).clamp(0.0, 1.0);
                let lit = ((lighting + 0.02) / 0.82).clamp(0.0, 1.0);
                let strength = edge * lit;
                color = mix(color, LIT_RIM, strength * 0.78);
            }

            canvas.put(x, y, color);
        }
    }
}

/// Multi-scale terrain height. The domain warp creates broad diagonal mineral
/// bands; medium and fine octaves create the broken 16-bit pixel clusters.
fn planet_height(dx: f32, dy: f32) -> f32 {
    let flow_x = dx + dy * 0.28;
    let flow_y = dy - dx * 0.20;

    let warp_x = (value_noise(flow_x * 0.14 + 5.0, flow_y * 0.13 + 19.0, 0x6C8E_9CF5) - 0.5) * 5.0;
    let warp_y = (value_noise(flow_x * 0.13 - 17.0, flow_y * 0.15 + 8.0, 0xB529_7A4D) - 0.5) * 4.0;

    let u = flow_x + warp_x;
    let v = flow_y + warp_y;
    let broad = value_noise(u * 0.14 + 19.0, v * 0.13 - 7.0, 0x41C6_4E6D);
    let medium = value_noise(u * 0.33 - 5.0, v * 0.31 + 13.0, 0x2A91_7B3D);
    let fine = value_noise(u * 0.72 + 3.0, v * 0.69 - 11.0, 0x6D2B_79F5);
    let grain = value_noise(u * 1.18 - 23.0, v * 1.12 + 29.0, 0x9E37_79B9);

    let mut height = broad * 0.40 + medium * 0.32 + fine * 0.21 + grain * 0.07;

    // Subtle impact depressions are part of the height map, so their rims
    // receive directional light like actual terrain.
    for (ox, oy, rx, ry, depth) in [
        (-23.0_f32, -18.0, 4.0_f32, 3.1_f32, 0.12_f32),
        (-13.0, -25.0, 3.3, 2.8, 0.10),
        (-29.0, -7.0, 3.0, 3.6, 0.09),
        (-19.0, 3.0, 2.8, 2.4, 0.08),
        (-7.0, -13.0, 3.8, 2.2, 0.08),
    ] {
        let qx = (dx - ox) / rx;
        let qy = (dy - oy) / ry;
        let q = (qx * qx + qy * qy).sqrt();
        if q < 0.72 {
            height -= depth * (1.0 - q / 0.72);
        } else if q < 1.0 {
            height += depth * 0.24 * (1.0 - (q - 0.72) / 0.28);
        }
    }

    height
}

/// Stable integer hash converted to [0, 1]. No RNG state and no allocations.
fn hash_noise(x: i32, y: i32, seed: u32) -> f32 {
    let mut value =
        (x as u32).wrapping_mul(0x8DA6_B343) ^ (y as u32).wrapping_mul(0xD816_3841) ^ seed;
    value ^= value >> 13;
    value = value.wrapping_mul(0x85EB_CA6B);
    value ^= value >> 16;
    (value & 0x00FF_FFFF) as f32 / 16_777_215.0
}

/// Smooth value noise. It is used only for the planet's terrain, not for the
/// background, so the rest of the panel remains clean and noise-free.
fn value_noise(x: f32, y: f32, seed: u32) -> f32 {
    let ix = x.floor() as i32;
    let iy = y.floor() as i32;
    let fx = x - ix as f32;
    let fy = y - iy as f32;
    let sx = fx * fx * (3.0 - 2.0 * fx);
    let sy = fy * fy * (3.0 - 2.0 * fy);

    let top_left = hash_noise(ix, iy, seed);
    let top_right = hash_noise(ix + 1, iy, seed);
    let bottom_left = hash_noise(ix, iy + 1, seed);
    let bottom_right = hash_noise(ix + 1, iy + 1, seed);

    let top = top_left + (top_right - top_left) * sx;
    let bottom = bottom_left + (bottom_right - bottom_left) * sx;
    top + (bottom - top) * sy
}

fn paint_large_star(canvas: &mut Canvas) {
    let (cx, cy) = (26, 25);

    // Свечение остаётся внутри карточки и не превращается в шумовой ореол.
    for y in cy - 9..=cy + 9 {
        for x in cx - 10..=cx + 10 {
            if !in_card(x, y) {
                continue;
            }
            let dx = (x - cx) as f32 / 10.0;
            let dy = (y - cy) as f32 / 9.0;
            let d = (dx * dx + dy * dy).sqrt();
            if d < 1.0 {
                canvas.blend(x, y, (85, 78, 190), (1.0 - d) * 0.20);
            }
        }
    }

    // Ступенчатый силуэт четырёхконечной звезды.
    for dy in -8i32..=8 {
        let half_width: i32 = match dy.abs() {
            0 => 8,
            1 => 5,
            2 => 3,
            3 => 2,
            4 => 2,
            5 => 1,
            6 => 1,
            7 => 1,
            _ => 0,
        };
        for dx in -half_width..=half_width {
            let radial = dx.abs() + dy.abs();
            let color = match radial {
                0..=1 => (248, 247, 255),
                2..=4 => (196, 190, 255),
                5..=7 => (151, 142, 246),
                _ => (116, 106, 225),
            };
            canvas.put(cx + dx, cy + dy, color);
        }
    }
    canvas.put(cx, cy, (255, 255, 255));
}

/// Двухслойная тонкая рамка и полупрозрачное внешнее свечение.
fn paint_card_border(canvas: &mut Canvas) {
    // Полупрозрачное свечение на прозрачных пикселях за пределами карточки.
    for y in HALO.1..HALO.3 {
        for x in HALO.0..HALO.2 {
            if !in_round_rect(x, y, HALO, HALO_RADIUS) || in_card(x, y) {
                continue;
            }

            let mut layer = 1;
            while layer < 7 && !in_round_rect(x, y, expand(CARD, layer), CARD_RADIUS + layer) {
                layer += 1;
            }
            let (color, alpha) = match layer {
                1..=2 => (INNER_LINE, 58),
                3..=4 => (OUTER_LINE, 35),
                _ => (OUTER_LINE, 18),
            };
            canvas.put_alpha(x, y, color, alpha);
        }
    }

    // Один чёткий контур. Верхние углы и участки верхней грани ярче.
    for y in CARD.1..CARD.3 {
        for x in CARD.0..CARD.2 {
            if !in_card(x, y) {
                continue;
            }
            let edge = !in_card(x - 1, y)
                || !in_card(x + 1, y)
                || !in_card(x, y - 1)
                || !in_card(x, y + 1);
            if !edge {
                continue;
            }

            let is_top = y <= CARD.1 + 1;
            let is_corner = (x <= CARD.0 + CARD_RADIUS && y <= CARD.1 + CARD_RADIUS)
                || (x >= CARD.2 - CARD_RADIUS - 1 && y <= CARD.1 + CARD_RADIUS);
            let color = if is_corner {
                CORNER_GLOW
            } else if is_top {
                INNER_LINE_BRIGHT
            } else if y >= CARD.3 - 2 {
                INNER_LINE
            } else if x >= CARD.2 - 2 {
                INNER_LINE_DIM
            } else {
                INNER_LINE
            };
            canvas.put(x, y, color);
        }
    }
}

/// Док — обычная мягко скруглённая прямоугольная капсула,
/// а не сужающаяся или ромбовидная игровая панель.
fn in_plate(x: i32, y: i32) -> bool {
    in_round_rect(x, y, PLATE, PLATE_RADIUS)
}

/// Небольшой запас вокруг дока для мягкой тени и Windows window region.
fn in_plate_expanded(x: i32, y: i32, pad: i32) -> bool {
    in_round_rect(x, y, expand(PLATE, pad), PLATE_RADIUS + pad)
}

fn in_planet(x: i32, y: i32) -> bool {
    in_card(x, y) && dist(x, y, PLANET_CX, PLANET_CY) <= PLANET_R as f32 + 0.5
}

/// Нижняя панель управления — скруглённая тёмная капсула,
/// слегка перекрывающая нижнюю границу основной карточки.
fn paint_control_panel(canvas: &mut Canvas) {
    // Сдержанная тень по внешнему краю. Она не должна превращаться в чёрную обводку.
    for y in PLATE.1 - 2..(PLATE.3 + 2).min(ART_H as i32) {
        for x in PLATE.0 - 2..PLATE.2 + 2 {
            if in_plate_expanded(x, y, 2) && !in_plate(x, y) {
                canvas.blend_alpha(x, y, (8, 8, 25), 0.16);
            }
        }
    }

    // Глубокий индиго с почти незаметным вертикальным перепадом.
    let height = (PLATE.3 - PLATE.1 - 1).max(1) as f32;
    for y in PLATE.1..PLATE.3 {
        let t = (y - PLATE.1) as f32 / height;
        let fill = mix(PLATE_TOP, PLATE_BOTTOM, t * 0.62);
        for x in PLATE.0..PLATE.2 {
            if in_plate(x, y) {
                canvas.put(x, y, fill);
            }
        }
    }

    // Один тонкий лавандовый контур и едва заметный верхний блик.
    outline(canvas, PLATE, PLATE_RADIUS, PLATE_EDGE);
    for x in PLATE.0 + 10..PLATE.2 - 10 {
        if in_plate(x, PLATE.1 + 1) {
            canvas.blend(x, PLATE.1 + 1, PLATE_HI, 0.28);
        }
    }
}

fn paint_buttons(canvas: &mut Canvas, is_playing: bool, hovered: Option<u8>, pressed: Option<u8>) {
    for (index, rect, is_play) in [(0_u8, PREV, false), (1, PLAY, true), (2, NEXT, false)] {
        let hover = hovered == Some(index);
        let down = pressed == Some(index);
        let radius = 5;

        // Свечение центральной кнопки и кнопки под курсором.
        if is_play || hover {
            let strength = if is_play { 0.27 } else { 0.15 };
            for y in rect.1 - 3..rect.3 + 3 {
                for x in rect.0 - 3..rect.2 + 3 {
                    if !in_round_rect(x, y, rect, radius)
                        && in_round_rect(x, y, expand(rect, 3), radius + 3)
                    {
                        canvas.blend_alpha(x, y, (124, 113, 237), strength);
                    }
                }
            }
        }

        let (from, to) = if is_play {
            match (down, hover) {
                (true, _) => (PLAY_FILL_DOWN, PLAY_FILL_DOWN),
                (false, true) => (PLAY_FILL_HOVER_TOP, PLAY_FILL_HOVER_BOTTOM),
                (false, false) => (PLAY_FILL_TOP, PLAY_FILL_BOTTOM),
            }
        } else if down {
            (BTN_FILL_DOWN, BTN_FILL_DOWN)
        } else if hover {
            (BTN_FILL_HOVER, BTN_FILL_HOVER)
        } else {
            (BTN_FILL, (25, 27, 73))
        };

        // Небольшая тень под корпусом.
        for y in rect.1 + 1..rect.3 + 1 {
            for x in rect.0 + 1..rect.2 + 1 {
                if in_round_rect(x, y, expand(rect, 1), radius + 1) {
                    canvas.blend_alpha(x, y, (5, 5, 20), 0.22);
                }
            }
        }

        for y in rect.1..rect.3 {
            let t = (y - rect.1) as f32 / (rect.3 - rect.1 - 1).max(1) as f32;
            let fill = mix(from, to, t);
            for x in rect.0..rect.2 {
                if in_round_rect(x, y, rect, radius) {
                    canvas.put(x, y, fill);
                }
            }
        }

        let line = if is_play {
            PLAY_LINE
        } else if hover {
            BTN_LINE_HOVER
        } else {
            BTN_LINE
        };
        outline(canvas, rect, radius, line);

        // Верхний левый пиксельный блик создаёт ощущение объёмной кнопки.
        for y in rect.1 + 1..(rect.1 + 5).min(rect.3) {
            for x in rect.0 + 1..(rect.0 + 6).min(rect.2) {
                if in_round_rect(x, y, rect, radius)
                    && (!in_round_rect(x - 1, y, rect, radius)
                        || !in_round_rect(x, y - 1, rect, radius))
                {
                    let highlight = if is_play {
                        (245, 242, 255)
                    } else {
                        (164, 157, 248)
                    };
                    canvas.blend(x, y, highlight, 0.46);
                }
            }
        }

        let shift = if down { 1 } else { 0 };
        let icon = if is_play { ICON_WHITE } else { ICON_SOFT };
        match index {
            1 => {
                if is_playing {
                    blit(canvas, rect, PAUSE_ICON, icon, 0, shift);
                } else {
                    blit(canvas, rect, PLAY_ICON, icon, 0, shift);
                }
            }
            2 => blit(canvas, rect, NEXT_ICON, icon, 0, shift),
            _ => blit(canvas, rect, PREV_ICON, icon, 0, shift),
        }
    }
}

// ---------- Пиксельные пиктограммы ----------

const PLAY_ICON: &[&str] = &[
    "##....", "###...", "####..", "#####.", "######", "#####.", "####..", "###...", "##....",
];

const PAUSE_ICON: &[&str] = &[
    "##..##", "##..##", "##..##", "##..##", "##..##", "##..##", "##..##", "##..##",
];

const PREV_ICON: &[&str] = &[
    "##.......",
    "##.....##",
    "##....###",
    "##...####",
    "##..#####",
    "##...####",
    "##....###",
    "##.....##",
    "##.......",
];

const NEXT_ICON: &[&str] = &[
    ".......##",
    "##.....##",
    "###....##",
    "####...##",
    "#####..##",
    "####...##",
    "###....##",
    "##.....##",
    ".......##",
];

fn blit(
    canvas: &mut Canvas,
    rect: (i32, i32, i32, i32),
    sprite: &[&str],
    color: Rgb,
    dx: i32,
    dy: i32,
) {
    let width = sprite.iter().map(|row| row.len()).max().unwrap_or(0) as i32;
    let height = sprite.len() as i32;
    let origin_x = rect.0 + (rect.2 - rect.0 - width) / 2 + dx;
    let origin_y = rect.1 + (rect.3 - rect.1 - height) / 2 + dy;

    for (row_index, row) in sprite.iter().enumerate() {
        for (column_index, ch) in row.chars().enumerate() {
            if ch == '#' {
                canvas.put(
                    origin_x + column_index as i32,
                    origin_y + row_index as i32,
                    color,
                );
            }
        }
    }
}

// ============================================================
// Пиксельные примитивы
// ============================================================

struct Canvas {
    w: usize,
    h: usize,
    px: Vec<egui::Color32>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            px: vec![egui::Color32::TRANSPARENT; w * h],
        }
    }

    fn in_bounds(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.w as i32 && y < self.h as i32
    }

    fn put(&mut self, x: i32, y: i32, color: Rgb) {
        if self.in_bounds(x, y) {
            self.px[y as usize * self.w + x as usize] =
                egui::Color32::from_rgb(color.0, color.1, color.2);
        }
    }

    fn put_alpha(&mut self, x: i32, y: i32, color: Rgb, alpha: u8) {
        if self.in_bounds(x, y) {
            self.px[y as usize * self.w + x as usize] =
                egui::Color32::from_rgba_unmultiplied(color.0, color.1, color.2, alpha);
        }
    }

    /// Смешивает RGB, сохраняя исходную прозрачность пикселя.
    fn blend(&mut self, x: i32, y: i32, color: Rgb, t: f32) {
        if !self.in_bounds(x, y) {
            return;
        }
        let index = y as usize * self.w + x as usize;
        let current = self.px[index];
        if current.a() == 0 {
            return;
        }

        let t = t.clamp(0.0, 1.0);
        let channel =
            |from: u8, to: u8| (from as f32 + (to as f32 - from as f32) * t).round() as u8;
        self.px[index] = egui::Color32::from_rgba_unmultiplied(
            channel(current.r(), color.0),
            channel(current.g(), color.1),
            channel(current.b(), color.2),
            current.a(),
        );
    }

    /// Смешивает цвет с существующим пикселем, а на прозрачной поверхности
    /// создаёт настоящий полупрозрачный пиксель — это нужно для внешнего glow.
    fn blend_alpha(&mut self, x: i32, y: i32, color: Rgb, strength: f32) {
        if !self.in_bounds(x, y) {
            return;
        }
        let index = y as usize * self.w + x as usize;
        let current = self.px[index];
        let strength = strength.clamp(0.0, 1.0);
        if current.a() == 0 {
            self.px[index] = egui::Color32::from_rgba_unmultiplied(
                color.0,
                color.1,
                color.2,
                (strength * 255.0).round() as u8,
            );
        } else {
            self.blend(x, y, color, strength);
        }
    }
}

fn in_card(x: i32, y: i32) -> bool {
    in_round_rect(x, y, CARD, CARD_RADIUS)
}

fn in_rect(x: i32, y: i32, rect: (i32, i32, i32, i32)) -> bool {
    x >= rect.0 && y >= rect.1 && x < rect.2 && y < rect.3
}

fn expand(rect: (i32, i32, i32, i32), by: i32) -> (i32, i32, i32, i32) {
    (rect.0 - by, rect.1 - by, rect.2 + by, rect.3 + by)
}

fn in_round_rect(x: i32, y: i32, rect: (i32, i32, i32, i32), radius: i32) -> bool {
    if !in_rect(x, y, rect) {
        return false;
    }
    let dx = (x - rect.0).min(rect.2 - 1 - x);
    let dy = (y - rect.1).min(rect.3 - 1 - y);
    if dx < radius && dy < radius {
        let cx = radius - dx;
        let cy = radius - dy;
        cx * cx + cy * cy <= radius * radius
    } else {
        true
    }
}

fn outline(canvas: &mut Canvas, rect: (i32, i32, i32, i32), radius: i32, color: Rgb) {
    for y in rect.1..rect.3 {
        for x in rect.0..rect.2 {
            if !in_round_rect(x, y, rect, radius) {
                continue;
            }
            let edge = !in_round_rect(x - 1, y, rect, radius)
                || !in_round_rect(x + 1, y, rect, radius)
                || !in_round_rect(x, y - 1, rect, radius)
                || !in_round_rect(x, y + 1, rect, radius);
            if edge {
                canvas.put(x, y, color);
            }
        }
    }
}

fn dist(x: i32, y: i32, cx: i32, cy: i32) -> f32 {
    (((x - cx).pow(2) + (y - cy).pow(2)) as f32).sqrt()
}

fn sparkle(canvas: &mut Canvas, cx: i32, cy: i32, radius: i32, color: Rgb) {
    for offset in -radius..=radius {
        let strength = if offset == 0 { 1.0 } else { 0.62 };
        canvas.blend_alpha(cx + offset, cy, color, strength);
        canvas.blend_alpha(cx, cy + offset, color, strength);
    }
    canvas.put(cx, cy, (248, 247, 255));
}

/// Зона, где маленькие звёзды не должны пересекать текст, главную звезду
/// или диск планеты.
fn star_forbidden(x: i32, y: i32) -> bool {
    if !in_card(x, y) {
        return true;
    }
    if (45..=151).contains(&x) && (10..=37).contains(&y) {
        return true;
    }
    let u = (x - 29) as f32 / 12.0;
    let v = (y - 22) as f32 / 12.0;
    if u * u + v * v < 1.0 {
        return true;
    }
    if in_planet(x, y) || dist(x, y, PLANET_CX, PLANET_CY) < PLANET_R as f32 + 5.0 {
        return true;
    }
    false
}
