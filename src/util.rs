//! Общие утилиты, не зависящие от UI и аудио.

/// Блокирует mutex и один раз на место вызова сообщает об отравлении.
///
/// `if let Ok(..) = mutex.lock()` молча игнорировал панику другого потока:
/// функция просто переставала что-либо делать без единой строки в логе.
/// Сообщение печатается один раз на точку вызова (`static` внутри макроса),
/// чтобы отравленный mutex не заспамил stderr в горячем цикле.
///
/// Возвращает `Option<MutexGuard<T>>` — та же форма, что у `lock().ok()`,
/// поэтому вызывающий код продолжает работать через `if let Some(..)`.
macro_rules! lock_or_log {
    ($mutex:expr, $what:expr) => {{
        static POISON_LOGGED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        match ($mutex).lock() {
            Ok(guard) => Some(guard),
            Err(_) => {
                if !POISON_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!(
                        "{}: mutex отравлен, изменения игнорируются",
                        $what
                    );
                }
                None
            }
        }
    }};
}
