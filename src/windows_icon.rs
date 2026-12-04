//! Установка иконки окна и кнопки на панели задач в Windows.
//!
//! Модуль компилируется только на Windows (см. `mod windows_icon` в main.rs).

use eframe::egui;

/// Ставит иконку окну приложения (и кнопке на панели задач) напрямую.
///
/// eframe ищет окно через `GetActiveWindow()`, а он возвращает NULL, пока
/// окно не получило фокус: при запуске из терминала окно открывается без
/// активации, `WM_SETICON` не вызывается — и кнопка на панели задач остаётся
/// с пустой иконкой. Здесь окно ищется по PID, поэтому фокус не нужен.
///
/// Возвращает `true`, когда иконка установлена. `false` означает, что окна
/// ещё нет (или не удалось собрать HICON) — нужно повторить позже.
pub(crate) fn apply_window_icon(icon: &egui::IconData) -> bool {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetSystemMetrics, GetWindowThreadProcessId, ICON_BIG, ICON_SMALL,
        IsWindowVisible, SM_CXICON, SM_CXSMICON, SendMessageW, WM_GETICON, WM_SETICON,
    };

    struct Search {
        pid: u32,
        hwnd: HWND,
    }

    unsafe extern "system" fn find_own_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let search = unsafe { &mut *(lparam as *mut Search) };
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid == search.pid && unsafe { IsWindowVisible(hwnd) } != 0 {
            search.hwnd = hwnd;
            return 0; // нашли — дальше не перебираем
        }
        1
    }

    /// Собирает HICON нужного размера из RGBA-данных иконки.
    fn make_hicon(rgba: &image::RgbaImage, size: i32) -> isize {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateIconFromResourceEx, LR_DEFAULTCOLOR,
        };

        let scaled =
            image::imageops::resize(rgba, size as u32, size as u32, image::imageops::Lanczos3);

        let mut png: Vec<u8> = Vec::new();
        let encoded = image::DynamicImage::ImageRgba8(scaled)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png);
        if encoded.is_err() {
            return 0;
        }

        // Тот же приём, что в eframe: `CreateIconFromResourceEx` понимает PNG
        // и сам собирает из него HICON с корректной альфой.
        unsafe {
            CreateIconFromResourceEx(
                png.as_ptr(),
                png.len() as u32,
                1,           // ficon: это иконка, а не курсор
                0x0003_0000, // версия ресурса иконки
                size,
                size,
                LR_DEFAULTCOLOR,
            ) as isize
        }
    }

    let Some(rgba) = image::RgbaImage::from_raw(icon.width, icon.height, icon.rgba.clone()) else {
        return false;
    };

    let mut search = Search {
        pid: std::process::id(),
        hwnd: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(find_own_window), &mut search as *mut Search as LPARAM);
    }
    if search.hwnd.is_null() {
        return false;
    }

    // Была ли иконка у окна ДО нас. Если её не было, Explorer мог запомнить
    // для этой кнопки «пустую» иконку и продолжит рисовать её даже после
    // WM_SETICON — тогда кэш нужно сбросить (см. ниже).
    let had_icon = unsafe { SendMessageW(search.hwnd, WM_GETICON, ICON_BIG as usize, 0) } != 0;

    // Сначала большая иконка (панель задач), потом маленькая (заголовок):
    // в этом порядке советует eframe, иначе Windows плохо масштабирует.
    let big = unsafe { GetSystemMetrics(SM_CXICON) };
    let small = unsafe { GetSystemMetrics(SM_CXSMICON) };

    let mut applied = true;
    for (size, kind) in [(big, ICON_BIG), (small, ICON_SMALL)] {
        let hicon = make_hicon(&rgba, size);
        if hicon == 0 {
            applied = false;
            continue;
        }
        unsafe {
            SendMessageW(search.hwnd, WM_SETICON, kind as usize, hicon);
        }
    }

    // Чиним последствия «жизни без иконки»: сбрасываем кэш оболочки ровно
    // один раз и только если иконки не было. На нормальном запуске (окно
    // получило фокус, eframe успел поставить иконку) сброса не будет.
    if applied && !had_icon {
        refresh_shell_icon_cache_once();
    }

    applied
}

/// Просит оболочку Windows перечитать кэш иконок — один раз на установку.
///
/// Explorer кэширует иконку кнопки по идентичности приложения. Если приложение
/// какое-то время работало без иконки, в кэш попадает «пустой лист», и он
/// переживает WM_SETICON — кнопка остаётся серой до перезапуска проводника.
/// `SHCNE_ASSOCCHANGED` инвалидирует этот кэш; это то же самое, что делает
/// `ie4uinit.exe -show`.
///
/// Сброс затрагивает иконки всей оболочки, поэтому делаем его однократно:
/// после этой сборки окно всегда получает иконку само, и кэш портить больше
/// нечему. Признак «уже сбрасывали» — файл-маркер рядом с state.json;
/// сам state.json не трогаем.
fn refresh_shell_icon_cache_once() {
    use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

    let Some(base_dirs) = directories::BaseDirs::new() else {
        return;
    };
    let dir = base_dirs.config_dir().join("EndlessDream");
    let marker = dir.join("icon-cache-refreshed");
    if marker.exists() {
        return;
    }

    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }

    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&marker, b"");
}
