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
//! Вся графика (фон, туманности, планета с кольцами, звёзды, рамка и кнопки)
//! рисуется в маленький пиксельный буфер 160×64 и показывается текстурой с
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
use crate::audio::AudioState;
use crate::{TrayRequest, TrayRequests, enqueue_tray_request, get_wake_ctx};
use eframe::egui;
use std::sync::{Arc, Mutex};

// ============================================================
// Тема: размеры (в пикселях арта) и палитра
// ============================================================

/// Каждый пиксель арта = 2 логических точки. Панель 160×64 арт-пикселей
/// даёт компактные 320×128 логических точек.
const ART_SCALE: f32 = 2.0;
const ART_W: usize = 160;
const ART_H: usize = 64;

/// Карточка чуть отступает от краёв окна, чтобы область окна можно было
/// обрезать точно по её ступенчатому контуру без срезанных пикселей.
const CARD: (i32, i32, i32, i32) = (3, 3, 157, 59);
const CARD_RADIUS: i32 = 6;

/// Внешний контур свечения: окно обрезается по нему вместе с карточкой,
/// поэтому ступенчатый ореол вокруг рамки виден целиком.
const HALO: (i32, i32, i32, i32) = (1, 1, 159, 61);
const HALO_RADIUS: i32 = 8;

/// Общая панель транспорта: стоит на карточке и немного выступает за её
/// нижнюю границу, до самого края окна.
const PANEL: (i32, i32, i32, i32) = (44, 38, 116, 62);
const PANEL_RADIUS: i32 = 5;

const PREV: (i32, i32, i32, i32) = (48, 41, 66, 59);
const PLAY: (i32, i32, i32, i32) = (71, 41, 89, 59);
const NEXT: (i32, i32, i32, i32) = (94, 41, 112, 59);

/// Планета примерно на четверть меньше прежней, прижата к правому краю и
/// частично уходит за внутренний контур.
const PLANET_CX: i32 = 152;
const PLANET_CY: i32 = 24;
const PLANET_R: i32 = 20;
const RING_RX: f32 = 27.0;
const RING_RY: f32 = 7.0;

const PANEL_WIDTH: f32 = ART_W as f32 * ART_SCALE;
const PANEL_HEIGHT: f32 = ART_H as f32 * ART_SCALE;
const PANEL_GAP: f32 = 4.0;

type Rgb = (u8, u8, u8);

// Фон: четыре оттенка, между которыми переход рисуется пиксельным
// дизерингом (без сглаженных градиентов).
const BG_STOPS: [Rgb; 4] = [(7, 8, 21), (9, 10, 30), (12, 12, 42), (16, 14, 54)];
const NEBULA_PURPLE: Rgb = (72, 50, 158);
const NEBULA_BLUE: Rgb = (34, 52, 140);
const NEBULA_INDIGO: Rgb = (30, 26, 78);

/// Матрица Байера 4×4 для ступенчатых переходов и мягких теней планеты.
const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

// Рамка.
const HALO_INNER: Rgb = (54, 40, 120);
const HALO_OUTER: Rgb = (22, 17, 52);
const FRAME: Rgb = (122, 122, 232);
const FRAME_LIGHT: Rgb = (170, 164, 255);
/// Внутренний светлый контур: непрозрачный ровный цвет, чтобы линия не
/// меняла оттенок поверх туманностей и звёзд.
const INNER_LINE: Rgb = (92, 88, 172);

// Планета: несколько оттенков фиолетового, тёмные «моря» и кратеры.
const PLANET_SHADES: [Rgb; 5] = [
    (20, 17, 44),
    (34, 28, 76),
    (52, 42, 108),
    (86, 74, 172),
    (128, 114, 220),
];
const PLANET_SEA: Rgb = (13, 11, 32);
const PLANET_RIM: Rgb = (178, 168, 255);
const RING_MAIN: Rgb = (122, 112, 214);
const RING_LIGHT: Rgb = (188, 180, 255);
const RING_DARK: Rgb = (60, 52, 126);

// Панель транспорта.
const PANEL_TOP: Rgb = (17, 16, 41);
const PANEL_BOTTOM: Rgb = (7, 7, 18);
const PANEL_LINE: Rgb = (116, 108, 212);
const PANEL_INNER: Rgb = (44, 40, 96);

// Кнопки.
const BTN_FILL: Rgb = (36, 37, 84);
const BTN_FILL_HOVER: Rgb = (58, 54, 124);
const BTN_FILL_DOWN: Rgb = (26, 26, 60);
const BTN_LINE: Rgb = (118, 116, 202);
const PLAY_FILL: Rgb = (108, 90, 244);
const PLAY_FILL_HOVER: Rgb = (132, 116, 255);
const PLAY_FILL_DOWN: Rgb = (84, 70, 200);
const PLAY_LINE: Rgb = (188, 178, 255);
const ICON_WHITE: Rgb = (242, 244, 255);

// Текст.
const TEXT_STYLE: egui::Color32 = egui::Color32::from_rgb(242, 240, 255);
const ARTIST_STYLE: egui::Color32 = egui::Color32::from_rgb(119, 125, 175);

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
            "Pause"
        } else {
            "Play"
        };
        let tooltip = self.current_track_label();
        let (title, artist) = self.current_track_parts();

        if let Some(mut state) = lock_or_log!(self.tray_panel, "состояние панели трея")
            && state.open
            && (state.is_playing != audio_state.is_playing
                || state.title != title
                || state.artist != artist)
        {
            state.is_playing = audio_state.is_playing;
            state.title = title;
            state.artist = artist;
            // Текст и иконка Play/Pause живут в текстуре и в тексте панели:
            // просим её перерисоваться, когда данные действительно изменились.
            ctx.request_repaint_of(Self::tray_panel_id());
        }

        if let Some(tray) = self.tray.as_mut() {
            tray.update_status(play_pause_text, &tooltip);
        }
    }

    /// Название текущего трека и исполнитель для панели.
    fn current_track_parts(&self) -> (String, String) {
        match self.current_track.and_then(|index| self.tracks.get(index)) {
            Some(track) => (track.title.clone(), track.artist.clone()),
            None => ("Ничего не играет".to_owned(), String::new()),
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

    let (is_playing, title, artist, closed) = {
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

        if focused == Some(true) {
            state.focused = true;
        }
        // Панель закрывается по потере фокуса (клик вне её), Escape и
        // системному закрытию окна.
        let mut close = escape || close_requested;
        if state.focused && focused == Some(false) {
            close = true;
        }
        if close {
            state.open = false;
        }

        (
            state.is_playing,
            state.title.clone(),
            state.artist.clone(),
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

/// Обрезает окно панели по ступенчатому контуру карточки.
///
/// Альфа окна на Windows композитится не всегда, поэтому прозрачный фон по
/// углам превращался бы в чёрные квадраты. Регион окна строится из тех же
/// `in_card`-пикселей, что и арт, — окно повторяет край карточки один в один
/// и не принимает клики мимо неё.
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
        EnumWindows, GetClientRect, GetWindowTextW, GetWindowThreadProcessId,
    };

    struct Finder {
        pid: u32,
        expected_width: i32,
        found: HWND,
    }

    /// Ширина видимой области окна в строке `y` (в пикселях арта):
    /// карточка со свечением плюс выступающая панель транспорта.
    fn row_span(y: i32) -> Option<(i32, i32)> {
        let mut lo = None;
        let mut hi = None;
        for x in 0..ART_W as i32 {
            if in_round_rect(x, y, HALO, HALO_RADIUS) || in_round_rect(x, y, PANEL, PANEL_RADIUS) {
                lo.get_or_insert(x);
                hi = Some(x);
            }
        }
        lo.zip(hi)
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

    let scale = expected_width as f32 / ART_W as f32;
    let region = unsafe { CreateRectRgn(0, 0, 0, 0) };
    if region.is_null() {
        return false;
    }

    // Соседние строки с одинаковой шириной склеиваем в один прямоугольник —
    // регион получается из десятка прямоугольников, а не из сотни.
    let mut run_start = 0;
    let mut run_span = row_span(0);
    for y in 1..=ART_H as i32 {
        let span = if y < ART_H as i32 { row_span(y) } else { None };
        if span != run_span {
            if let Some((lo, hi)) = run_span {
                let row = unsafe {
                    CreateRectRgn(
                        (lo as f32 * scale).floor() as i32,
                        (run_start as f32 * scale).floor() as i32,
                        ((hi + 1) as f32 * scale).ceil() as i32,
                        (y as f32 * scale).ceil() as i32,
                    )
                };
                if !row.is_null() {
                    unsafe { CombineRgn(region, region, row, RGN_OR) };
                    unsafe { DeleteObject(row) };
                }
            }
            run_span = span;
            run_start = y;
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
    let title_rect = egui::Rect::from_min_size(
        egui::pos2(38.0 * ART_SCALE, 9.0 * ART_SCALE),
        egui::vec2(84.0 * ART_SCALE, 13.0 * ART_SCALE),
    );
    // Мягкая фиолетовая тень: текст не теряется на звёздах.
    ui.put(
        title_rect.translate(egui::vec2(0.0, 1.0)),
        egui::Label::new(
            egui::RichText::new(title)
                .font(egui::FontId::monospace(15.0))
                .color(egui::Color32::from_rgba_unmultiplied(120, 100, 255, 90)),
        )
        .truncate(),
    );
    ui.put(
        title_rect,
        egui::Label::new(
            egui::RichText::new(title)
                .font(egui::FontId::monospace(15.0))
                .color(TEXT_STYLE),
        )
        .truncate(),
    );

    if !artist.is_empty() {
        let artist_rect = egui::Rect::from_min_size(
            egui::pos2(39.0 * ART_SCALE, 23.0 * ART_SCALE),
            egui::vec2(82.0 * ART_SCALE, 9.0 * ART_SCALE),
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
    paint_background(&mut canvas);
    paint_stars(&mut canvas);
    paint_planet(&mut canvas);
    paint_large_star(&mut canvas);
    paint_stars_foreground(&mut canvas);
    paint_card_border(&mut canvas);
    paint_control_panel(&mut canvas);
    paint_buttons(&mut canvas, is_playing, hovered, pressed);
    egui::ColorImage::new([ART_W, ART_H], canvas.px)
}

/// Тёмный космический фон: пиксельный дизеринг вместо размытого градиента,
/// две туманности и едва заметная индиговая дымка сверху.
fn paint_background(canvas: &mut Canvas) {
    let (x0, y0, x1, y1) = CARD;
    for y in y0..y1 {
        let t = (y - y0) as f32 / (y1 - y0 - 1) as f32;
        for x in x0..x1 {
            if !in_card(x, y) {
                continue;
            }
            let mut color = bg_color(x, y, t);

            // Фиолетовое свечение за планетой справа.
            let d = dist(x, y, PLANET_CX - 16, PLANET_CY + 10) / 52.0;
            if d < 1.0 {
                color = mix(color, NEBULA_PURPLE, quantize((1.0 - d) * 0.32));
            }
            // Холодное синее — слева снизу.
            let d = dist(x, y, 16, 66) / 54.0;
            if d < 1.0 {
                color = mix(color, NEBULA_BLUE, quantize((1.0 - d) * 0.24));
            }
            // Индиговая дымка у верхней кромки.
            let d = dist(x, y, 72, 2) / 46.0;
            if d < 1.0 {
                color = mix(color, NEBULA_INDIGO, quantize((1.0 - d) * 0.18));
            }
            canvas.put(x, y, color);
        }
    }
}

/// Цвет фона по вертикали: четыре оттенка, между ними — дизеринг Байера.
fn bg_color(x: i32, y: i32, t: f32) -> Rgb {
    let pos = t.clamp(0.0, 1.0) * (BG_STOPS.len() - 1) as f32;
    let index = (pos.floor() as usize).min(BG_STOPS.len() - 2);
    let frac = pos - index as f32;
    let threshold = (BAYER[(y & 3) as usize][(x & 3) as usize] as f32 + 0.5) / 16.0;
    if frac > threshold {
        BG_STOPS[index + 1]
    } else {
        BG_STOPS[index]
    }
}

/// Мягкое смешение с шагом 1/6: туманности остаются ступенчатыми, а не
/// размытыми.
fn quantize(t: f32) -> f32 {
    (t.clamp(0.0, 1.0) * 6.0).round() / 6.0
}

fn paint_stars(canvas: &mut Canvas) {
    let mut seed: u32 = 0x9e37_79b9;
    for i in 0..70 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let fx = (seed >> 9 & 0x7FFF) as f32 / 32_767.0;
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let fy = (seed >> 9 & 0x7FFF) as f32 / 32_767.0;
        let x = CARD.0 + 2 + (fx * (CARD.2 - CARD.0 - 4) as f32) as i32;
        let y = CARD.1 + 2 + (fy * (CARD.3 - CARD.1 - 4) as f32) as i32;

        if star_forbidden(x, y) {
            continue;
        }

        let color = match i % 7 {
            0 => (238, 240, 255),
            1 => (204, 206, 255),
            2 => (174, 176, 240),
            3 => (146, 150, 214),
            4 => (120, 124, 190),
            5 => (100, 104, 166),
            _ => (84, 88, 148),
        };
        canvas.put(x, y, color);
        if i % 11 == 0 {
            blend(canvas, x + 1, y, color, 0.4);
            blend(canvas, x, y + 1, color, 0.4);
        }
    }
}

/// Яркие звёзды-акценты разного размера: маленькие крестики и одиночные
/// точки. Немного, чтобы не перегружать карточку.
fn paint_stars_foreground(canvas: &mut Canvas) {
    for (x, y, r) in [(9, 39, 2), (29, 47, 1), (8, 8, 1), (31, 11, 1)] {
        plus(canvas, x, y, r, (204, 206, 255));
    }
    for (x, y, r) in [(130, 12, 1), (140, 47, 2), (127, 50, 1)] {
        plus(canvas, x, y, r, (172, 168, 246));
    }
    for (x, y) in [(26, 33), (137, 57), (121, 54)] {
        canvas.put(x, y, (150, 148, 224));
    }
}

fn paint_planet(canvas: &mut Canvas) {
    // Ореол вокруг планеты — мягкий слой, сами пиксели планеты не размываются.
    let halo = PLANET_R + 10;
    for y in (PLANET_CY - halo).max(CARD.1)..(PLANET_CY + halo).min(CARD.3) {
        for x in (PLANET_CX - halo).max(CARD.0)..(PLANET_CX + halo).min(CARD.2) {
            if !in_card(x, y) {
                continue;
            }
            let d = dist(x, y, PLANET_CX, PLANET_CY);
            if d > PLANET_R as f32 && d < halo as f32 {
                let t = 1.0 - (d - PLANET_R as f32) / (halo - PLANET_R) as f32;
                blend(canvas, x, y, (88, 66, 198), quantize(t * 0.2));
            }
        }
    }

    // Дальняя половина кольца — за планетой.
    paint_ring(canvas, false);

    // Диск: пиксельная светотень, тёмные «моря» и кратеры.
    for y in (PLANET_CY - PLANET_R)..=(PLANET_CY + PLANET_R) {
        for x in (PLANET_CX - PLANET_R)..=(PLANET_CX + PLANET_R) {
            if !in_card(x, y) {
                continue;
            }
            let dx = (x - PLANET_CX) as f32;
            let dy = (y - PLANET_CY) as f32;
            let d = (dx * dx + dy * dy).sqrt();
            if d > PLANET_R as f32 + 0.2 {
                continue;
            }

            // Источник света сверху-слева, терминатор — справа-снизу.
            let light = (0.62 - (dx * 0.58 + dy * 0.82) / PLANET_R as f32 * 0.62).clamp(0.0, 1.0);
            let mut color = dithered_shade(x, y, light, &PLANET_SHADES);

            // Тёмные участки поверхности.
            for (ox, oy, rx, ry) in [
                (-7.0_f32, -3.0, 6.0, 4.0),
                (4.0, 7.0, 5.0, 3.0),
                (-1.0, -11.0, 4.0, 2.0),
            ] {
                let nd = ((dx - ox) / rx).powi(2) + ((dy - oy) / ry).powi(2);
                if nd < 1.0 {
                    color = mix(color, PLANET_SEA, quantize((1.0 - nd) * 0.55));
                }
            }

            // Кратеры: тёмное дно и светлая кромка со стороны света.
            for (ox, oy, cr) in [
                (-8.0_f32, -6.0, 3.2),
                (7.0, -3.0, 2.4),
                (-3.0, 6.0, 2.6),
                (9.0, 7.0, 1.6),
                (-11.0, 3.0, 1.4),
            ] {
                let cd = ((dx - ox).powi(2) + (dy - oy).powi(2)).sqrt();
                if cd <= cr {
                    color = mix(color, PLANET_SEA, 0.5);
                    if (dx - ox) + (dy - oy) > cr * 0.9 {
                        color = mix(color, (8, 7, 20), 0.35);
                    }
                } else if cd <= cr + 0.9 && (dx - ox) + (dy - oy) < 0.0 {
                    color = mix(color, PLANET_RIM, 0.4);
                }
            }

            // Тонкий лимб: светлый сверху-слева, тёмный снизу-справа.
            if d > PLANET_R as f32 - 1.2 {
                if light > 0.5 {
                    color = mix(color, PLANET_RIM, 0.5);
                } else {
                    color = mix(color, (8, 7, 20), 0.55);
                }
            }

            canvas.put(x, y, color);
        }
    }

    // Ближняя половина кольца — поверх планеты.
    paint_ring(canvas, true);
}

/// Кольцо: аккуратная дуга в один-два пикселя, задняя половина темнее.
fn paint_ring(canvas: &mut Canvas, front: bool) {
    let steps = 1400;
    for i in 0..steps {
        let a = i as f32 / steps as f32 * std::f32::consts::TAU;
        let ey = RING_RY * a.sin();
        if (ey >= 0.0) != front {
            continue;
        }
        let ex = RING_RX * a.cos();
        let x = PLANET_CX + ex.round() as i32;
        let y = PLANET_CY + ey.round() as i32;
        if !in_card(x, y) {
            continue;
        }
        if front {
            // Передняя дуга: светлая линия с тёмной подложкой.
            blend(canvas, x, y, RING_LIGHT, 0.9);
            blend(canvas, x, y + 1, RING_MAIN, 0.7);
            blend(canvas, x, y - 1, RING_DARK, 0.35);
        } else {
            // Задняя дуга уходит за планету и выглядит темнее.
            blend(canvas, x, y, RING_DARK, 0.85);
            blend(canvas, x, y - 1, RING_MAIN, 0.45);
        }
    }
}

/// Ступенчатая светотень по палитре: между соседними оттенками переход
/// рисуется дизерингом Байера.
fn dithered_shade(x: i32, y: i32, t: f32, stops: &[Rgb]) -> Rgb {
    let pos = t.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
    let index = (pos.floor() as usize).min(stops.len() - 2);
    let frac = pos - index as f32;
    let threshold = (BAYER[(y & 3) as usize][(x & 3) as usize] as f32 + 0.5) / 16.0;
    if frac > threshold {
        stops[index + 1]
    } else {
        stops[index]
    }
}

/// Большая четырёхконечная звезда слева — главный акцент декора.
fn paint_large_star(canvas: &mut Canvas) {
    let (cx, cy) = (17, 20);
    let arm: i32 = 6;

    // Очень мягкое свечение, чтобы звезда светилась, но не «мылила» фон.
    for y in cy - 8..=cy + 8 {
        for x in cx - 8..=cx + 8 {
            if !in_card(x, y) {
                continue;
            }
            let d = dist(x, y, cx, cy);
            if d < 8.0 {
                blend(
                    canvas,
                    x,
                    y,
                    (96, 78, 200),
                    quantize((1.0 - d / 8.0) * 0.16),
                );
            }
        }
    }

    // Тонкие оси и чуть более яркое ядро.
    let color = (222, 224, 255);
    for d in -arm..=arm {
        canvas.put(cx + d, cy, color);
        canvas.put(cx, cy + d, color);
    }
    canvas.fill(cx - 1, cy - 1, cx + 1, cy + 1, (255, 255, 255));
    for (dx, dy) in [(-2, -2), (2, -2), (-2, 2), (2, 2)] {
        canvas.put(cx + dx, cy + dy, (204, 204, 255));
    }
    // Короткие диагональные искры — звезда остаётся четырёхконечной.
    for (dx, dy) in [(-3, -3), (3, -3), (-3, 3), (3, 3)] {
        canvas.put(cx + dx, cy + dy, (148, 142, 220));
    }
}

/// Рамка карточки: ступенчатое свечение, основной контур и тонкая светлая
/// линия внутри. Углы плавные по композиции, но остаются пиксельными.
fn paint_card_border(canvas: &mut Canvas) {
    let (x0, y0, x1, y1) = CARD;

    // Внешнее фиолетовое свечение: два пиксельных слоя вокруг карточки.
    for y in HALO.1..HALO.3 {
        for x in HALO.0..HALO.2 {
            if in_card(x, y) || !in_round_rect(x, y, HALO, HALO_RADIUS) {
                continue;
            }
            let inner = in_round_rect(x, y, expand(CARD, 1), CARD_RADIUS + 1);
            canvas.put(x, y, if inner { HALO_INNER } else { HALO_OUTER });
        }
    }

    // Основная линия рамки.
    for y in y0..y1 {
        for x in x0..x1 {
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
            // Светлый акцент на верхней и левой кромке, основной цвет — ниже.
            let accent = (y == y0 && x < x0 + 56) || (x == x0 && y < y0 + 34);
            canvas.put(x, y, if accent { FRAME_LIGHT } else { FRAME });
        }
    }

    // Тонкий светлый контур на расстоянии двух пикселей от края.
    let inset = (x0 + 2, y0 + 2, x1 - 2, y1 - 2);
    let inset_radius = (CARD_RADIUS - 2).max(1);
    for y in inset.1..inset.3 {
        for x in inset.0..inset.2 {
            if !in_round_rect(x, y, inset, inset_radius) {
                continue;
            }
            let edge = !in_round_rect(x - 1, y, inset, inset_radius)
                || !in_round_rect(x + 1, y, inset, inset_radius)
                || !in_round_rect(x, y - 1, inset, inset_radius)
                || !in_round_rect(x, y + 1, inset, inset_radius);
            if edge {
                canvas.put(x, y, INNER_LINE);
            }
        }
    }
}

/// Общая панель транспорта: тёмная объёмная подложка со светящейся рамкой,
/// которая немного выступает за нижний край карточки.
fn paint_control_panel(canvas: &mut Canvas) {
    let (x0, y0, x1, y1) = PANEL;

    // Мягкая тень и фиолетовый ореол вокруг панели (только внутри карточки).
    for y in y0 - 2..y1 {
        for x in x0 - 2..x1 + 2 {
            if in_rect(x, y, PANEL) || !in_round_rect(x, y, expand(PANEL, 2), PANEL_RADIUS + 2) {
                continue;
            }
            if !in_card(x, y) {
                continue;
            }
            if y >= y0 + 3 {
                blend(canvas, x, y, (5, 4, 14), 0.32);
            } else {
                blend(canvas, x, y, PANEL_LINE, 0.10);
            }
        }
    }

    // Корпус с вертикальными полосами — без сглаженных градиентов.
    for y in y0..y1 {
        let t = (y - y0) as f32 / (y1 - y0 - 1) as f32;
        let fill = mix(PANEL_TOP, PANEL_BOTTOM, t);
        for x in x0..x1 {
            if in_round_rect(x, y, PANEL, PANEL_RADIUS) {
                canvas.put(x, y, fill);
            }
        }
    }

    // Светящаяся рамка и внутренняя кромка.
    outline(canvas, PANEL, PANEL_RADIUS, PANEL_LINE);
    outline_inset(canvas, PANEL, PANEL_RADIUS, 2, PANEL_INNER, 0.9);
    // Верхний блик панели.
    for x in x0 + 5..x1 - 5 {
        if in_round_rect(x, y0 + 1, PANEL, PANEL_RADIUS) {
            blend(canvas, x, y0 + 1, (190, 180, 255), 0.14);
        }
    }
}

fn paint_buttons(canvas: &mut Canvas, is_playing: bool, hovered: Option<u8>, pressed: Option<u8>) {
    for (index, rect, is_play) in [(0_u8, PREV, false), (1, PLAY, true), (2, NEXT, false)] {
        let hover = hovered == Some(index);
        let down = pressed == Some(index);

        let (fill, line) = match (is_play, down, hover) {
            (true, true, _) => (PLAY_FILL_DOWN, PLAY_LINE),
            (true, false, true) => (PLAY_FILL_HOVER, PLAY_LINE),
            (true, false, false) => (PLAY_FILL, PLAY_LINE),
            (false, true, _) => (BTN_FILL_DOWN, BTN_LINE),
            (false, false, true) => (BTN_FILL_HOVER, BTN_LINE),
            (false, false, false) => (BTN_FILL, BTN_LINE),
        };

        // Свечение: у центральной кнопки постоянное, у боковых — при наведении.
        // Намеренно мягкое, чтобы не забивать панель.
        if is_play || hover {
            let glow = if is_play { PLAY_FILL } else { FRAME };
            let strength = if is_play { 0.22 } else { 0.16 };
            for y in rect.1 - 2..rect.3 + 2 {
                for x in rect.0 - 2..rect.2 + 2 {
                    if in_round_rect(x, y, rect, 3) {
                        continue;
                    }
                    if in_round_rect(x, y, expand(rect, 2), 5) {
                        canvas.blend_alpha(x, y, glow, strength);
                    }
                }
            }
        }

        // Корпус.
        for y in rect.1..rect.3 {
            for x in rect.0..rect.2 {
                if in_round_rect(x, y, rect, 3) {
                    canvas.put(x, y, fill);
                }
            }
        }
        outline(canvas, rect, 3, line);
        // Внутренняя светлая рамка.
        outline_inset(canvas, rect, 3, 2, line, 0.45);
        // Верхний блик.
        for x in rect.0 + 4..rect.2 - 4 {
            blend(canvas, x, rect.1 + 1, (232, 230, 255), 0.22);
        }
        // Нажатие: верхняя внутренняя тень.
        if down {
            for x in rect.0 + 3..rect.2 - 3 {
                blend(canvas, x, rect.1 + 1, (0, 0, 0), 0.35);
                blend(canvas, x, rect.1 + 2, (0, 0, 0), 0.20);
            }
        }

        let shift = if down { 1 } else { 0 };
        match index {
            1 => {
                if is_playing {
                    blit(canvas, rect, PAUSE_ICON, ICON_WHITE, 0, shift);
                } else {
                    blit(canvas, rect, PLAY_ICON, ICON_WHITE, 0, shift);
                }
            }
            2 => blit(canvas, rect, NEXT_ICON, ICON_WHITE, 0, shift),
            _ => blit(canvas, rect, PREV_ICON, ICON_WHITE, 0, shift),
        }
    }
}

// ---------- пиктограммы (пиксельные спрайты) ----------

const PLAY_ICON: &[&str] = &[
    ".##....", ".###...", ".####..", ".#####.", ".######", ".#####.", ".####..", ".###...",
    ".##....",
];

const PAUSE_ICON: &[&str] = &[
    "##..##", "##..##", "##..##", "##..##", "##..##", "##..##", "##..##", "##..##",
];

const PREV_ICON: &[&str] = &[
    "##......", "##....##", "##..####", "########", "########", "##..####", "##....##", "##......",
];

const NEXT_ICON: &[&str] = &[
    "......##", "##....##", "####..##", "########", "########", "####..##", "##....##", "......##",
];

/// Рисует спрайт по центру прямоугольника кнопки.
fn blit(
    canvas: &mut Canvas,
    rect: (i32, i32, i32, i32),
    sprite: &[&str],
    color: Rgb,
    dx: i32,
    dy: i32,
) {
    let w = sprite.iter().map(|row| row.len()).max().unwrap_or(0) as i32;
    let h = sprite.len() as i32;
    let ox = rect.0 + (rect.2 - rect.0 - w) / 2 + dx;
    let oy = rect.1 + (rect.3 - rect.1 - h) / 2 + dy;
    for (row_index, row) in sprite.iter().enumerate() {
        for (col_index, ch) in row.chars().enumerate() {
            if ch == '#' {
                canvas.put(ox + col_index as i32, oy + row_index as i32, color);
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

    /// Смешивает цвет с уже нарисованным пикселем. Прозрачные пиксели
    /// остаются прозрачными — так декор не выходит за карточку.
    fn blend(&mut self, x: i32, y: i32, color: Rgb, t: f32) {
        if !self.in_bounds(x, y) {
            return;
        }
        let c = self.px[y as usize * self.w + x as usize];
        if c.a() == 0 {
            return;
        }
        let t = t.clamp(0.0, 1.0);
        let ch = |from: u8, to: u8| (from as f32 + (to as f32 - from as f32) * t).round() as u8;
        self.px[y as usize * self.w + x as usize] = egui::Color32::from_rgba_unmultiplied(
            ch(c.r(), color.0),
            ch(c.g(), color.1),
            ch(c.b(), color.2),
            c.a(),
        );
    }

    /// Смешивает полупрозрачный цвет поверх пикселя. Прозрачные пиксели
    /// заполняются цветом: вся видимая область ограничена контуром карточки.
    fn blend_alpha(&mut self, x: i32, y: i32, color: Rgb, t: f32) {
        if !self.in_bounds(x, y) {
            return;
        }
        let c = self.px[y as usize * self.w + x as usize];
        if c.a() == 0 {
            self.put(x, y, color);
        } else {
            self.blend(x, y, color, t);
        }
    }

    fn fill(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: Rgb) {
        for y in y0..y1 {
            for x in x0..x1 {
                self.put(x, y, color);
            }
        }
    }
}

fn blend(canvas: &mut Canvas, x: i32, y: i32, color: Rgb, t: f32) {
    canvas.blend(x, y, color, t);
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

/// Прямоугольник со «срезанными» пиксельными углами.
fn in_round_rect(x: i32, y: i32, rect: (i32, i32, i32, i32), radius: i32) -> bool {
    if !in_rect(x, y, rect) {
        return false;
    }
    let dx = (x - rect.0).min(rect.2 - 1 - x);
    let dy = (y - rect.1).min(rect.3 - 1 - y);
    if dx < radius && dy < radius {
        (radius - dx) + (radius - dy) <= radius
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

fn outline_inset(
    canvas: &mut Canvas,
    rect: (i32, i32, i32, i32),
    radius: i32,
    inset: i32,
    color: Rgb,
    strength: f32,
) {
    let inner = (
        rect.0 + inset,
        rect.1 + inset,
        rect.2 - inset,
        rect.3 - inset,
    );
    let r = (radius - inset).max(1);
    for y in inner.1..inner.3 {
        for x in inner.0..inner.2 {
            if !in_round_rect(x, y, inner, r) {
                continue;
            }
            let edge = !in_round_rect(x - 1, y, inner, r)
                || !in_round_rect(x + 1, y, inner, r)
                || !in_round_rect(x, y - 1, inner, r)
                || !in_round_rect(x, y + 1, inner, r);
            if edge {
                blend(canvas, x, y, color, strength);
            }
        }
    }
}

fn dist(x: i32, y: i32, cx: i32, cy: i32) -> f32 {
    (((x - cx).pow(2) + (y - cy).pow(2)) as f32).sqrt()
}

fn plus(canvas: &mut Canvas, cx: i32, cy: i32, r: i32, color: Rgb) {
    for d in -r..=r {
        let t = if d == 0 { 1.0 } else { 0.6 };
        blend(canvas, cx + d, cy, color, t);
        blend(canvas, cx, cy + d, color, t);
    }
    canvas.put(cx, cy, (255, 255, 255));
}

/// Запретные зоны для случайных звёзд: текст, крупная звезда, планета.
fn star_forbidden(x: i32, y: i32) -> bool {
    if !in_card(x, y) {
        return true;
    }
    if (34..=126).contains(&x) && (5..=36).contains(&y) {
        return true;
    }
    if dist(x, y, 17, 20) < 11.0 {
        return true;
    }
    if dist(x, y, PLANET_CX, PLANET_CY) < PLANET_R as f32 + 4.0 {
        return true;
    }
    false
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let ch = |from: u8, to: u8| (from as f32 + (to as f32 - from as f32) * t).round() as u8;
    (ch(a.0, b.0), ch(a.1, b.1), ch(a.2, b.2))
}
