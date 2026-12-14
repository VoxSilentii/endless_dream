#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod util;

mod audio;
mod i18n;
mod library;
mod m4a;
mod state;
mod ui;
mod youtube;

#[cfg(target_os = "windows")]
mod windows_icon;
#[cfg(target_os = "windows")]
pub(crate) use windows_icon::apply_window_icon;

use eframe::egui;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem},
};
use ui::MusicPlayerApp;

// Иконки встроены в .exe через include_bytes! — работают с любого ПК,
// из любой папки, без assets/ рядом с exe.
const TRAY_ICON_BYTES: &[u8] = include_bytes!("../assets/tray_icon.png");
const APP_ICON_BYTES: &[u8] = include_bytes!("../assets/icon.png");

/// Сколько ждать второго клика, если платформа не сообщает двойной клик
/// отдельным событием. На Windows берём системную настройку.
const FALLBACK_DOUBLE_CLICK_MS: u64 = 400;

/// Действие, которое системный поток трея передаёт UI-потоку.
///
/// Обработчики трея живут в потоках ОС и не имеют права трогать
/// `AudioController`/`Sink` напрямую. Они только кладут команду в очередь,
/// а UI-поток на своём тике выполняет её существующими методами.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TrayRequest {
    /// Развернуть главное окно.
    Show,
    /// Выйти из приложения.
    Quit,
    /// Play/Pause тем же путём, что кнопка в панели управления.
    PlayPause,
    Next,
    Prev,
    /// Изменить громкость из компактной панели (0.0..=1.0).
    SetVolume(f32),
    /// Показать компактную панель рядом с иконкой трея.
    /// Координаты — физические пиксели из события клика.
    ShowPanel {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    /// Скрыть компактную панель. Нужен при правом клике: панель всегда
    /// поверх окон, поэтому перед показом нативного меню её надо убрать.
    HidePanel,
}

pub(crate) type TrayRequests = Arc<Mutex<Vec<TrayRequest>>>;

/// ID пунктов меню трея: обработчик событий создаётся раньше, чем трей.
#[derive(Clone)]
pub(crate) struct TrayMenuIds {
    show: MenuId,
    quit: MenuId,
    play_pause: MenuId,
    next: MenuId,
    prev: MenuId,
}

/// Хэндлы пунктов меню, чьи подписи зависят только от языка интерфейса.
///
/// `MenuId` в `TrayMenuIds` нужен обработчику событий, а `MenuItem` здесь —
/// чтобы UI-поток менял текст уже созданных нативных пунктов через
/// `set_text`, не пересобирая меню.
///
/// На Linux обновление на месте недоступно (меню живёт в GTK-потоке), но
/// структура всё равно создаётся в `build_tray`, поэтому поля не читаются.
#[cfg_attr(target_os = "linux", allow(dead_code))]
struct TrayMenuLabels {
    show: MenuItem,
    next: MenuItem,
    prev: MenuItem,
    quit: MenuItem,
}

/// Иконка трея и точечные хэндлы для обновления текста/подсказки.
///
/// Меню не пересобирается: `MenuItem` — дешёвый Rc-хэндл, его текст можно
/// менять на месте, а `set_tooltip` обновляет только NOTIFYICONDATA.
/// На Linux (GTK-поток) таких хэндлов нет — там фоновое обновление
/// текста недоступно, но иконка создаётся в отдельном потоке.
pub(crate) struct Tray {
    #[cfg(target_os = "linux")]
    _thread: std::thread::JoinHandle<()>,
    #[cfg(not(target_os = "linux"))]
    icon: tray_icon::TrayIcon,
    #[cfg(not(target_os = "linux"))]
    play_pause_item: MenuItem,
    #[cfg(not(target_os = "linux"))]
    menu_labels: TrayMenuLabels,
    last_play_pause_text: String,
    last_show_text: String,
    last_next_text: String,
    last_prev_text: String,
    last_quit_text: String,
    last_tooltip: String,
}

pub(crate) type TrayHandle = Tray;

impl Tray {
    #[cfg(target_os = "linux")]
    fn from_thread(thread: std::thread::JoinHandle<()>) -> Self {
        Self {
            _thread: thread,
            last_play_pause_text: "Play".to_owned(),
            last_show_text: i18n::tr("Show", "Показать").to_owned(),
            last_next_text: i18n::tr("Next", "Следующий").to_owned(),
            last_prev_text: i18n::tr("Prev", "Предыдущий").to_owned(),
            last_quit_text: i18n::tr("Quit", "Выход").to_owned(),
            last_tooltip: "Endless Dream".to_owned(),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn new(
        icon: tray_icon::TrayIcon,
        play_pause_item: MenuItem,
        menu_labels: TrayMenuLabels,
    ) -> Self {
        Self {
            icon,
            play_pause_item,
            menu_labels,
            last_play_pause_text: "Play".to_owned(),
            last_show_text: i18n::tr("Show", "Показать").to_owned(),
            last_next_text: i18n::tr("Next", "Следующий").to_owned(),
            last_prev_text: i18n::tr("Prev", "Предыдущий").to_owned(),
            last_quit_text: i18n::tr("Quit", "Выход").to_owned(),
            last_tooltip: "Endless Dream".to_owned(),
        }
    }

    /// Обновляет подписи пунктов, зависящих от языка (`Show/Next/Prev/Quit`).
    ///
    /// Строки сравниваются с прошлым значением: `set_text` — syscall, поэтому
    /// при неизменном языке не дёргаем его каждый кадр. Play/Pause приходит
    /// отдельно в `update_status`: его текст зависит ещё и от состояния.
    pub(crate) fn update_labels(&mut self, show: &str, next: &str, prev: &str, quit: &str) {
        let show_changed = self.last_show_text != show;
        let next_changed = self.last_next_text != next;
        let prev_changed = self.last_prev_text != prev;
        let quit_changed = self.last_quit_text != quit;
        if !(show_changed || next_changed || prev_changed || quit_changed) {
            return;
        }

        #[cfg(not(target_os = "linux"))]
        {
            if show_changed {
                self.menu_labels.show.set_text(show);
            }
            if next_changed {
                self.menu_labels.next.set_text(next);
            }
            if prev_changed {
                self.menu_labels.prev.set_text(prev);
            }
            if quit_changed {
                self.menu_labels.quit.set_text(quit);
            }
        }

        self.last_show_text = show.to_owned();
        self.last_next_text = next.to_owned();
        self.last_prev_text = prev.to_owned();
        self.last_quit_text = quit.to_owned();
    }

    /// Обновляет текст пункта Play/Pause и подсказку иконки.
    ///
    /// Сравниваем с прошлым значением: `set_text`/`set_tooltip` — syscall'ы,
    /// дёргать их каждый кадр ради неизменившейся строки незачем.
    pub(crate) fn update_status(&mut self, play_pause_text: &str, tooltip: &str) {
        let text_changed = self.last_play_pause_text != play_pause_text;
        let tooltip_changed = self.last_tooltip != tooltip;
        if !text_changed && !tooltip_changed {
            return;
        }

        #[cfg(not(target_os = "linux"))]
        {
            if text_changed {
                self.play_pause_item.set_text(play_pause_text);
            }
            if tooltip_changed && let Err(error) = self.icon.set_tooltip(Some(tooltip)) {
                eprintln!("Не удалось обновить подсказку трея: {error}");
            }
        }

        self.last_play_pause_text = play_pause_text.to_owned();
        self.last_tooltip = tooltip.to_owned();
    }
}

/// Необязательный «прямой» будильник root, использующий EventLoopProxy.
///
/// `egui::Context::request_repaint_of(ROOT)` не гарантирует новый
/// backend-колбэк, если repaint уже ожидает обработки. Этот канал отправляет
/// eframe `UserEvent::RequestRepaint` напрямую через winit.
type RootWake = Arc<dyn Fn(u64) + Send + Sync>;
static ROOT_WAKE: std::sync::OnceLock<RootWake> = std::sync::OnceLock::new();

/// Кладёт команду в очередь UI-потока и будит egui.
pub(crate) fn enqueue_tray_request(
    requests: &TrayRequests,
    wake_ctx: &Arc<Mutex<Option<egui::Context>>>,
    request: TrayRequest,
) {
    enqueue_tray_request_inner(
        requests,
        wake_ctx,
        request,
        ROOT_WAKE.get().map(|wake| wake.as_ref()),
    );
}

fn enqueue_tray_request_inner(
    requests: &TrayRequests,
    wake_ctx: &Arc<Mutex<Option<egui::Context>>>,
    request: TrayRequest,
    wake_root: Option<&(dyn Fn(u64) + Send + Sync)>,
) {
    if let Some(mut queue) = lock_or_log!(requests, "запросы трея") {
        queue.push(request);
    }
    if let Some(ctx) = get_wake_ctx(wake_ctx) {
        // Будим именно root viewport: его `App::logic` разбирает общую
        // очередь. `request_repaint()` адресовал бы текущий viewport, и
        // вызов из Tray Panel будил бы только саму панель.
        ctx.request_repaint_of(egui::ViewportId::ROOT);
        let root_pass = ctx.cumulative_pass_nr_for(egui::ViewportId::ROOT);
        if let Some(wake_root) = wake_root {
            wake_root(root_pass);
        }
    }
}

fn double_click_interval() -> Duration {
    #[cfg(target_os = "windows")]
    {
        // Системная настройка «скорость двойного клика» из панели управления.
        let millis =
            unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() } as u64;
        if millis > 0 {
            return Duration::from_millis(millis);
        }
    }
    Duration::from_millis(FALLBACK_DOUBLE_CLICK_MS)
}

/// Состояние распознавания одиночного/двойного клика по иконке.
struct TrayClickState {
    /// Время первого клика из текущей пары.
    last_click: Option<Instant>,
    /// После распознанного двойного клика игнорируем «хвостовой» Click,
    /// который Windows присылает после нативного DoubleClick.
    suppress_until: Option<Instant>,
}

/// Возвращает сохранённый egui::Context.
pub(crate) fn get_wake_ctx(wake_ctx: &Arc<Mutex<Option<egui::Context>>>) -> Option<egui::Context> {
    lock_or_log!(wake_ctx, "wake_ctx").and_then(|guard| guard.as_ref().cloned())
}

/// Загружает PNG и преобразует его в RGBA-иконку tray-icon.
fn load_tray_icon(bytes: &[u8]) -> Option<Icon> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();

    Icon::from_rgba(rgba.into_raw(), width, height).ok()
}
fn load_window_icon(bytes: &[u8]) -> Option<egui::IconData> {
    let decoded = match image::load_from_memory(bytes) {
        Ok(image) => image,
        Err(error) => {
            eprintln!("Не удалось загрузить иконку окна: {error}");
            return None;
        }
    };
    const MAX_SIDE: u32 = 256;
    let mut rgba = decoded.into_rgba8();
    if rgba.width() > MAX_SIDE || rgba.height() > MAX_SIDE {
        rgba = image::imageops::resize(
            &rgba,
            MAX_SIDE,
            MAX_SIDE,
            image::imageops::FilterType::Nearest,
        );
    }

    let (width, height) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

/// Создаёт меню и сам TrayIcon. Вызывается в подходящем для платформы потоке.
fn build_tray(
    icon: Icon,
) -> Result<(tray_icon::TrayIcon, TrayMenuIds, MenuItem, TrayMenuLabels), String> {
    let show_item = MenuItem::new(i18n::tr("Show", "Показать"), true, None);
    let play_pause_item = MenuItem::new(i18n::tr("Play", "Играть"), true, None);
    let next_item = MenuItem::new(i18n::tr("Next", "Следующий"), true, None);
    let prev_item = MenuItem::new(i18n::tr("Prev", "Предыдущий"), true, None);
    let quit_item = MenuItem::new(i18n::tr("Quit", "Выход"), true, None);

    let ids = TrayMenuIds {
        show: show_item.id().clone(),
        quit: quit_item.id().clone(),
        play_pause: play_pause_item.id().clone(),
        next: next_item.id().clone(),
        prev: prev_item.id().clone(),
    };
    // Дешёвый Rc-хэндл: через него UI-поток меняет текст «Play»/«Pause».
    let play_pause_handle = play_pause_item.clone();
    // Остальные подписи зависят только от языка; храним хэндлы, чтобы
    // перелокализовывать их на месте без пересборки меню.
    let labels = TrayMenuLabels {
        show: show_item.clone(),
        next: next_item.clone(),
        prev: prev_item.clone(),
        quit: quit_item.clone(),
    };

    let menu = Menu::new();
    menu.append(&show_item)
        .map_err(|error| format!("не удалось добавить пункт меню «Показать»: {error}"))?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|error| format!("не удалось добавить разделитель меню: {error}"))?;
    menu.append(&play_pause_item)
        .map_err(|error| format!("не удалось добавить пункт меню «Play/Pause»: {error}"))?;
    menu.append(&next_item)
        .map_err(|error| format!("не удалось добавить пункт меню «Next»: {error}"))?;
    menu.append(&prev_item)
        .map_err(|error| format!("не удалось добавить пункт меню «Prev»: {error}"))?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|error| format!("не удалось добавить разделитель меню: {error}"))?;
    menu.append(&quit_item)
        .map_err(|error| format!("не удалось добавить пункт меню «Выход»: {error}"))?;

    let builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon)
        .with_tooltip("Endless Dream");

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let builder = builder.with_menu_on_left_click(false);

    let tray = builder.build().map_err(|error| {
        format!(
            "Windows отказала в регистрации иконки трея: {error}. \
             Обычно это значит, что процесс запущен с пониженной целостностью \
             (Low IL): так бывает, если папка с .exe помечена как Low или \
             приложение запущено внутри песочницы"
        )
    })?;

    Ok((tray, ids, play_pause_handle, labels))
}

#[cfg(target_os = "linux")]
pub(crate) fn create_tray() -> (Option<Tray>, Option<TrayMenuIds>) {
    let (sender, receiver) = std::sync::mpsc::sync_channel::<Result<TrayMenuIds, String>>(1);

    let tray_thread = match std::thread::Builder::new()
        .name("rust-player-tray-gtk".to_owned())
        .spawn(move || {
            if let Err(error) = gtk::init() {
                let message = format!("не удалось инициализировать GTK для трея: {error}");
                eprintln!("{message}");
                let _ = sender.send(Err(message));
                return;
            }
            let tray_result = match load_tray_icon(TRAY_ICON_BYTES) {
                Some(icon) => build_tray(icon),
                None => Err("файл иконки трея недоступен".to_owned()),
            };

            match tray_result {
                Ok((tray, ids, _play_pause_item, _labels)) => {
                    if sender.send(Ok(ids)).is_ok() {
                        // Иконка остаётся живой, пока работает GTK main loop.
                        gtk::main();
                    }
                    drop(tray);
                }
                Err(error) => {
                    eprintln!("Не удалось создать трей: {error}");
                    let _ = sender.send(Err(error));
                }
            }
        }) {
        Ok(handle) => handle,
        Err(error) => {
            eprintln!("Не удалось запустить GTK-поток трея: {error}");
            return (None, None);
        }
    };

    match receiver.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(Ok(ids)) => (Some(Tray::from_thread(tray_thread)), Some(ids)),
        Ok(Err(_)) => (None, None),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // GTK мог зависнуть на gtk::init() (нет $DISPLAY, проблемы Wayland).
            // Не блокируем запуск плеера навсегда — стартуем без трея.
            eprintln!("GTK-поток трея не ответил за 5 секунд — запускаемся без трея");
            (None, None)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            eprintln!("GTK-поток трея завершился до инициализации");
            (None, None)
        }
    }
}

// На Windows/macOS иконка создаётся из AppCreator: это тот же поток, в котором
// работает eframe. На macOS так гарантируется, что NSApp уже инициализирован.
#[cfg(not(target_os = "linux"))]
pub(crate) fn create_tray() -> (Option<Tray>, Option<TrayMenuIds>) {
    let Some(icon) = load_tray_icon(TRAY_ICON_BYTES) else {
        return (None, None);
    };

    match build_tray(icon) {
        Ok((icon, ids, play_pause_item, labels)) => {
            (Some(Tray::new(icon, play_pause_item, labels)), Some(ids))
        }
        Err(error) => {
            // Трей не критичен для работы плеера: сообщение увидит UI,
            // а здесь оставляем след для запуска из терминала.
            eprintln!("{error}");
            (None, None)
        }
    }
}

#[cfg(target_os = "windows")]
struct SingleInstanceGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(target_os = "windows")]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

/// Пытается захватить именованный мьютекс.
/// `None` — приложение уже запущено; `Some(guard)` — этот экземпляр первый
/// (или мьютекс недоступен, тогда не мешаем запуску).
#[cfg(target_os = "windows")]
fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Local\\EndlessDream.SingleInstance\0"
        .encode_utf16()
        .collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };

    if handle.is_null() {
        // Не смогли создать мьютекс — не блокируем запуск.
        return Some(SingleInstanceGuard(handle));
    }

    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(handle);
        }
        return None;
    }

    Some(SingleInstanceGuard(handle))
}

/// Проверяет, что окно принадлежит именно этому исполняемому файлу.
#[cfg(target_os = "windows")]
unsafe fn window_belongs_to_current_exe(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use std::path::PathBuf;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 {
        return false;
    }

    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }

    let mut buffer = [0u16; 1024];
    let mut size = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size) };
    unsafe {
        CloseHandle(process);
    }

    if ok == 0 {
        return false;
    }

    let path = PathBuf::from(String::from_utf16_lossy(&buffer[..size as usize]));
    let Ok(current) = std::env::current_exe() else {
        return true;
    };
    let normalize =
        |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    normalize(&path) == normalize(&current)
}

/// Поднимает окно уже запущенного экземпляра.
#[cfg(target_os = "windows")]
fn focus_existing_instance() {
    use windows_sys::Win32::Foundation::HWND;
    // (убрал AttachThreadInput, GetCurrentThreadId)
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, FindWindowExW, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
    };

    let title: Vec<u16> = "Endless Dream\0".encode_utf16().collect();

    // Ищем окно с нашим заголовком, но проверяем, что оно принадлежит именно
    // этому exe: иначе можно развернуть чужое приложение с тем же именем.
    // Ограничиваем число проверяемых окон, чтобы патологический случай
    // (сотни одноимённых окон) не подвешивал запуск.
    const MAX_WINDOWS_TO_CHECK: usize = 64;
    let mut after: HWND = std::ptr::null_mut();
    let mut found: HWND = std::ptr::null_mut();
    for _ in 0..MAX_WINDOWS_TO_CHECK {
        after = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                after,
                std::ptr::null(),
                title.as_ptr(),
            )
        };
        if after.is_null() {
            break;
        }
        if unsafe { window_belongs_to_current_exe(after) } {
            found = after;
            break;
        }
    }

    if found.is_null() {
        return;
    }

    unsafe {
        // Окно могло быть скрыто в трей — сначала показываем, потом разворачиваем.
        ShowWindow(found, SW_SHOW);
        ShowWindow(found, SW_RESTORE);

        // Без AttachThreadInput: это focus-stealing паттерн, Defender
        // считает его подозрительным (так делают malware/overlay).
        BringWindowToTop(found);
        SetForegroundWindow(found);
    }
}

/// Сигналит уже запущенному экземпляру показать себя — через именованное
/// событие, а не напрямую через WinAPI (см. комментарий в `main()`).
/// Если по какой-то причине событие не открылось (например, первый
/// экземпляр ещё не успел его создать), откатываемся на старый способ —
/// лучше окно "грубо" развернётся, чем не развернётся вообще.
#[cfg(target_os = "windows")]
fn signal_existing_instance_to_show() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};

    let name: Vec<u16> = "Local\\EndlessDream.ShowEvent\0".encode_utf16().collect();
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };

    if handle.is_null() {
        focus_existing_instance();
        return;
    }

    unsafe {
        SetEvent(handle);
        CloseHandle(handle);
    }
}

/// Создаёт именованное событие и запускает поток, который ждёт сигнала от
/// второго запуска exe (`signal_existing_instance_to_show`) и, получив его,
/// просит окно показаться тем же путём, что и левый клик по иконке трея —
/// через `tray_requests` + пробуждение контекста. Это гарантирует, что
/// winit/egui увидят показ окна через свой собственный механизм, а не в
/// обход него через прямой ShowWindow из чужого процесса.
#[cfg(target_os = "windows")]
fn spawn_show_signal_listener(
    tray_requests: TrayRequests,
    wake_ctx: Arc<Mutex<Option<egui::Context>>>,
) {
    use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

    let name: Vec<u16> = "Local\\EndlessDream.ShowEvent\0".encode_utf16().collect();
    // Автосброс (bManualReset = 0): каждый сигнал обрабатывается один раз.
    let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if handle.is_null() {
        // Не смогли создать событие — второй запуск просто откатится на
        // старый способ (focus_existing_instance) сам по себе.
        return;
    }

    // HANDLE — сырой указатель (`*mut c_void`), а `std::thread::spawn`
    // требует Send. Передаём его как usize: поток живёт до конца процесса,
    // и закрывать handle из другого потока не нужно.
    let handle = handle as usize;

    std::thread::spawn(move || {
        loop {
            // WAIT_OBJECT_0 == 0.
            if unsafe { WaitForSingleObject(handle as _, INFINITE) } != 0 {
                break;
            }
            enqueue_tray_request(&tray_requests, &wake_ctx, TrayRequest::Show);
        }
    });
}

fn main() -> eframe::Result<()> {
    // Паника в GUI-процессе иначе остаётся только кодом возврата 101:
    // stderr у windows_subsystem-сборки никто не видит. Дублируем её
    // с бэктрейсом в файл, чтобы сбой можно было разобрать постфактум.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        let text = format!("{info}\n\n{backtrace}\n");
        let path = std::env::temp_dir().join("endless_dream_panic.log");
        let _ = std::fs::write(path, text);
        default_hook(info);
    }));
    // Single-instance lock: второй запуск не создаёт ещё одно окно/трей,
    // а просто разворачивает уже работающий экземпляр.
    #[cfg(target_os = "windows")]
    let _single_instance = match acquire_single_instance() {
        Some(guard) => guard,
        None => {
            // ВАЖНО: раньше здесь напрямую звали ShowWindow/SetForegroundWindow
            // по чужому HWND. Это меняет видимость окна в обход winit —
            // winit (в первом процессе) не знает, что окно показали, и
            // продолжает считать его скрытым. Из-за этого следующий клик
            // по крестику ломался: CancelClose срабатывал, а повторный
            // Visible(false) был уже «неотличим» от текущего состояния —
            // окно оставалось открытым, будто клика не было.
            // Теперь вместо прямого WinAPI-вызова просто сигналим первому
            // процессу через именованное событие — он сам покажет себя
            // тем же путём, что и клик по иконке трея (через tray_requests),
            // и состояние winit останется согласованным.
            signal_existing_instance_to_show();
            return Ok(());
        }
    };

    // Язык нужен ещё до создания трея: его пункты меню строятся сразу.
    // Файл состояния крошечный, повторное чтение в UI незаметно.
    if let Some(saved) = state::load_state() {
        i18n::set(i18n::Lang::from_code(&saved.language));
    }

    let wake_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
    // Запросы из трея (меню и клики по иконке) копятся здесь и применяются
    // на UI-потоке в update(). Системные обработчики аудио не трогают.
    let tray_requests: TrayRequests = Arc::new(Mutex::new(Vec::new()));
    // Состояние компактной панели из трея делят UI-поток и её viewport.
    let tray_panel: ui::TrayPanel = Arc::new(Mutex::new(ui::TrayPanelState::default()));

    // Слушаем сигнал от второго запуска exe (см. signal_existing_instance_to_show)
    // и показываем окно тем же путём, что и клик по трею — через tray_requests,
    // а не напрямую через WinAPI, чтобы не расходиться с состоянием winit.
    #[cfg(target_os = "windows")]
    spawn_show_signal_listener(Arc::clone(&tray_requests), Arc::clone(&wake_ctx));

    // ID пунктов меню нужны обработчику, который регистрируется до run_native.
    let menu_item_ids: Arc<Mutex<Option<TrayMenuIds>>> = Arc::new(Mutex::new(None));

    // На Linux GTK должен иметь собственный event loop ещё до запуска eframe.
    #[cfg(target_os = "linux")]
    let tray_setup = create_tray();

    // На Linux ID меню уже доступны после создания трея.
    #[cfg(target_os = "linux")]
    if let Some(ids) = tray_setup.1.clone() {
        if let Some(mut slot) = lock_or_log!(menu_item_ids, "ID меню трея") {
            *slot = Some(ids);
        }
    }
    // Обработчик пунктов контекстного меню.
    let menu_wake_ctx = Arc::clone(&wake_ctx);
    let menu_ids_for_handler = Arc::clone(&menu_item_ids);
    let menu_requests = Arc::clone(&tray_requests);

    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let request = lock_or_log!(menu_ids_for_handler, "ID меню трея").and_then(|ids| {
            let ids = ids.as_ref()?;
            if event.id == ids.show {
                Some(TrayRequest::Show)
            } else if event.id == ids.quit {
                Some(TrayRequest::Quit)
            } else if event.id == ids.play_pause {
                Some(TrayRequest::PlayPause)
            } else if event.id == ids.next {
                Some(TrayRequest::Next)
            } else if event.id == ids.prev {
                Some(TrayRequest::Prev)
            } else {
                None
            }
        });

        if let Some(request) = request {
            enqueue_tray_request(&menu_requests, &menu_wake_ctx, request);
        }
    }));

    // Клик по иконке: одиночный — панель управления, двойной — главное окно.
    //
    // Панель показываем сразу по отпусканию кнопки, не дожидаясь системного
    // интервала двойного клика: раньше она появлялась только через ~500 мс.
    // Если пришёл второй клик или нативный DoubleClick (Windows), они
    // закрывают панель и открывают главное окно. «Хвостовой» Click после
    // DoubleClick подавляем, чтобы панель не открылась снова.
    let tray_wake_ctx = Arc::clone(&wake_ctx);
    let tray_wake_requests = Arc::clone(&tray_requests);
    let tray_click_state = Arc::new(Mutex::new(TrayClickState {
        last_click: None,
        suppress_until: None,
    }));

    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } => {
                let now = Instant::now();
                let interval = double_click_interval();

                let show_panel = {
                    let Some(mut state) = lock_or_log!(tray_click_state, "клики трея")
                    else {
                        return;
                    };

                    // «Хвост» нативного DoubleClick уже отработал.
                    if state.suppress_until.is_some_and(|until| now < until) {
                        return;
                    }

                    let is_double = state
                        .last_click
                        .is_some_and(|last| now.saturating_duration_since(last) <= interval);

                    if is_double {
                        state.last_click = None;
                        state.suppress_until = Some(now + interval);
                        false
                    } else {
                        state.last_click = Some(now);
                        true
                    }
                };

                if show_panel {
                    enqueue_tray_request(
                        &tray_wake_requests,
                        &tray_wake_ctx,
                        TrayRequest::ShowPanel {
                            x: rect.position.x,
                            y: rect.position.y,
                            width: rect.size.width as f64,
                            height: rect.size.height as f64,
                        },
                    );
                } else {
                    enqueue_tray_request(&tray_wake_requests, &tray_wake_ctx, TrayRequest::Show);
                }
            }
            TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                let valid = {
                    let Some(mut state) = lock_or_log!(tray_click_state, "клики трея")
                    else {
                        return;
                    };
                    let now = Instant::now();
                    let interval = double_click_interval();
                    // Настоящий двойной клик принимаем только после
                    // зафиксированного первого клика (или его подавленного
                    // «хвоста»). Одиночный DoubleClick без первого клика
                    // игнорируем, чтобы не показывать главное окно случайно.
                    let valid = state
                        .last_click
                        .is_some_and(|last| now.saturating_duration_since(last) <= interval)
                        || state.suppress_until.is_some_and(|until| now < until);
                    state.last_click = None;
                    state.suppress_until = Some(now + interval);
                    valid
                };
                if valid {
                    enqueue_tray_request(&tray_wake_requests, &tray_wake_ctx, TrayRequest::Show);
                }
            }
            // ПКМ открывает нативное контекстное меню трея. Панель всегда
            // поверх окон, поэтому прячем её окно синхронно ещё до того, как
            // tray-icon вызовет TrackPopupMenu, — иначе меню окажется под
            // панелью и будет виден только его край.
            TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Down,
                ..
            } => {
                crate::ui::hide_tray_panel_window_now();
                if let Some(mut state) = lock_or_log!(tray_click_state, "клики трея") {
                    state.last_click = None;
                }
                enqueue_tray_request(&tray_wake_requests, &tray_wake_ctx, TrayRequest::HidePanel);
            }
            _ => {}
        }
    }));

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 720.0])
        .with_min_inner_size([800.0, 600.0])
        .with_title("Endless Dream")
        // Прозрачность нужна панели трея (её окно — deferred-viewport).
        // GL-конфиг с альфа-каналом выбирается один раз по этому флагу,
        // поэтому он стоит на корневом окне; само главное окно закрашено
        // фоном целиком, так что визуально ничего не меняется.
        .with_transparent(true);

    // Иконка окна/панели задач. Если файл недоступен — просто стартуем с
    // системной иконкой, это не ошибка.
    let window_icon = load_window_icon(APP_ICON_BYTES);
    if let Some(icon) = window_icon.clone() {
        viewport = viewport.with_icon(icon);
    }

    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    // Свой EventLoop нужен, чтобы получить публичный EventLoopProxy для
    // гарантированного пробуждения root. eframe::run_native не отдаёт proxy.
    let mut builder = winit::event_loop::EventLoop::<eframe::UserEvent>::with_user_event();
    if let Some(hook) = options.event_loop_builder.take() {
        hook(&mut builder);
    }
    let event_loop = builder.build().map_err(eframe::Error::WinitEventLoop)?;

    let proxy = Arc::new(Mutex::new(event_loop.create_proxy()));
    let wake: RootWake = Arc::new(move |cumulative_pass_nr| {
        if let Ok(proxy) = proxy.lock() {
            let _ = proxy.send_event(eframe::UserEvent::RequestRepaint {
                viewport_id: egui::ViewportId::ROOT,
                when: Instant::now(),
                cumulative_pass_nr,
            });
        }
    });
    let _ = ROOT_WAKE.set(wake);

    let mut app = eframe::create_native(
        "Endless Dream",
        options,
        Box::new(move |cc| {
            // Приложение всегда тёмное. Без этого egui 0.34 следовал системной
            // теме Windows (у нас включена светлая), и стандартные виджеты —
            // включая ползунок прокрутки — получали цвета Visuals::light():
            // серый в покое и чёрный при наведении, то есть «исчезали».
            cc.egui_ctx.set_theme(egui::Theme::Dark);

            // Компактная тёмная тема.
            let mut style = (*cc.egui_ctx.global_style()).clone();

            style.spacing.item_spacing = egui::vec2(4.0, 4.0);
            style.spacing.window_margin = egui::Margin::same(6);
            style.spacing.button_padding = egui::vec2(6.0, 3.0);

            style.visuals = egui::Visuals::dark();

            // Tooltip (подсказки при наведении) — тёмная тема в стиле приложения.
            // window_fill — фон всплывающего окна, window_stroke — его рамка,
            // widgets.noninteractive.fg_stroke.color — текст внутри.
            // Tooltip: фон + рамка + цвет текста.
            // Frame::popup берёт extreme_bg_color для фона и window_stroke
            // для рамки, а НЕ window_fill (это для обычных окон).
            style.visuals.extreme_bg_color = egui::Color32::from_rgb(16, 19, 43); // SURFACE
            style.visuals.window_stroke =
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(44, 38, 80)); // BORDER
            style.visuals.widgets.noninteractive.fg_stroke.color =
                egui::Color32::from_rgb(226, 220, 255); // PRIMARY_TEXT
            style.visuals.panel_fill = egui::Color32::from_rgb(8, 9, 29); // BG

            style.visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(23, 26, 54);
            style.visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(44, 36, 92);
            style.visuals.widgets.active.bg_fill = egui::Color32::from_rgb(52, 40, 112);
            style.visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(23, 26, 54);
            style.visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(44, 36, 92);
            style.visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(52, 40, 112);
            style.visuals.selection.bg_fill = egui::Color32::from_rgb(52, 40, 112);
            style.visuals.selection.stroke =
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(165, 139, 255));
            // Пиксельная геометрия: только лёгкое ступенчатое скругление.
            style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(3);
            style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(3);
            style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(3);
            style.visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(3);

            // Убираем I-beam курсор при наведении на лейблы.
            style.interaction.selectable_labels = false;

            cc.egui_ctx.set_global_style(style);

            // Загружаем кастомный шрифт ДО первого кадра, иначе первый
            // кадр окна отрисуется дефолтным системным шрифтом.
            {
                use eframe::egui;
                const PIXEL_FONT_BYTES: &[u8] = include_bytes!("../assets/DepartureMono.otf");
                const PIXEL_FONT_NAME: &str = "Pixelify Sans";

                let mut fonts = egui::FontDefinitions::default();
                fonts.font_data.insert(
                    PIXEL_FONT_NAME.to_owned(),
                    egui::FontData::from_static(PIXEL_FONT_BYTES).into(),
                );

                // Кастомный шрифт — ПЕРВЫЙ в списке (значит, используется, пока в нём
                // есть нужный глиф), но дефолтные шрифты egui НЕ удаляем: они остаются
                // в конце списка как фолбэк для кириллицы/иероглифов/эмодзи и т.п.,
                // которых может не быть в пиксельном шрифте. Раньше `.clear()` стирал
                // этот фолбэк — отсюда "пропадающие" кириллические названия треков.
                let proportional = fonts
                    .families
                    .entry(egui::FontFamily::Proportional)
                    .or_default();
                proportional.insert(0, PIXEL_FONT_NAME.to_owned());

                let monospace = fonts
                    .families
                    .entry(egui::FontFamily::Monospace)
                    .or_default();
                monospace.insert(0, PIXEL_FONT_NAME.to_owned());

                cc.egui_ctx.set_fonts(fonts);
            }
            // Просим перерисовать окно сразу — на случай, если первый
            // кадр уже был отрисован до set_fonts.
            cc.egui_ctx.request_repaint();

            #[cfg(target_os = "linux")]
            let (tray, _) = tray_setup;
            #[cfg(not(target_os = "linux"))]
            let (tray, menu_ids) = create_tray();

            // На Windows/macOS трей создаётся здесь, поэтому ID сохраняются здесь же.
            #[cfg(not(target_os = "linux"))]
            if let Some(ids) = menu_ids
                && let Some(mut slot) = lock_or_log!(menu_item_ids, "ID меню трея")
            {
                *slot = Some(ids);
            }

            // eframe 0.34: AppCreator возвращает Result<Box<dyn App>
            Ok(Box::new(MusicPlayerApp::new(
                tray,
                Arc::clone(&tray_requests),
                Arc::clone(&wake_ctx),
                window_icon,
                Arc::clone(&menu_item_ids),
                Arc::clone(&tray_panel),
            )))
        }),
        &event_loop,
    );

    let result = event_loop
        .run_app(&mut app)
        .map_err(eframe::Error::WinitEventLoop);
    result
}

#[cfg(test)]
mod tray_wake_tests {
    use super::{TrayRequest, enqueue_tray_request, enqueue_tray_request_inner};
    use crate::TrayRequests;
    use eframe::egui::{self, ViewportId};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Прямой wake должен вызываться на каждый enqueue, даже если egui уже
    /// считает repaint ROOT ожидающим.
    #[test]
    fn direct_wake_survives_outstanding_repaint() {
        let ctx = egui::Context::default();
        let panel_id = ViewportId::from_hash_of("test-tray-panel-wake");
        let queue: TrayRequests = Arc::new(Mutex::new(Vec::new()));
        let wake = Arc::new(Mutex::new(Some(ctx.clone())));
        let calls = AtomicUsize::new(0);

        let mut input = egui::RawInput::default();
        input.viewport_id = panel_id;
        input
            .viewports
            .insert(panel_id, egui::ViewportInfo::default());

        let _ = ctx.run_ui(input, |ui| {
            let ctx = ui.ctx();
            let pass = ctx.cumulative_pass_nr_for(ViewportId::ROOT);
            let wake_root = |reported_pass: u64| {
                assert_eq!(reported_pass, pass);
                calls.fetch_add(1, Ordering::Relaxed);
            };

            enqueue_tray_request_inner(&queue, &wake, TrayRequest::Next, Some(&wake_root));
            // После первого запроса repaint уже ожидает обработки; второй
            // enqueue обязан всё равно вызвать прямой wake.
            assert!(ctx.has_requested_repaint_for(&ViewportId::ROOT));
            enqueue_tray_request_inner(&queue, &wake, TrayRequest::Prev, Some(&wake_root));
            assert!(ctx.has_requested_repaint_for(&ViewportId::ROOT));
        });

        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(
            queue.lock().expect("очередь запросов").len(),
            2,
            "порядок и количество запросов не должны меняться"
        );
    }

    /// Команда из дочернего viewport (Tray Panel) должна будить ROOT:
    /// именно его `App::logic` забирает очередь.
    #[test]
    fn enqueue_from_child_viewport_wakes_root() {
        let ctx = egui::Context::default();
        let panel_id = ViewportId::from_hash_of("test-tray-panel");
        let queue: TrayRequests = Arc::new(Mutex::new(Vec::new()));
        let wake = Arc::new(Mutex::new(Some(ctx.clone())));

        let mut input = egui::RawInput::default();
        input.viewport_id = panel_id;
        input
            .viewports
            .insert(panel_id, egui::ViewportInfo::default());

        let _ = ctx.run_ui(input, |ui| {
            let ctx = ui.ctx();
            assert_eq!(ctx.viewport_id(), panel_id);
            enqueue_tray_request(&queue, &wake, TrayRequest::Next);
            assert!(
                ctx.has_requested_repaint_for(&ViewportId::ROOT),
                "root viewport должен быть разбужен"
            );
        });

        assert!(
            !queue.lock().expect("очередь запросов").is_empty(),
            "запрос должен остаться в очереди"
        );
    }
}
