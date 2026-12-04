//! Минимальная локализация интерфейса: английский (по умолчанию) и русский.
//!
//! Язык хранится глобально, чтобы строки можно было переводить и в UI-потоке,
//! и в фоновых модулях (аудио, библиотека, состояние), не протаскивая `Lang`
//! через каждую функцию. Переключение в настройках сразу влияет на все
//! последующие вызовы [`tr`].

use std::sync::atomic::{AtomicU8, Ordering};

/// Поддерживаемые языки интерфейса.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Ru,
}

impl Lang {
    /// Все языки в порядке показа в настройках.
    pub const ALL: [Lang; 2] = [Lang::En, Lang::Ru];

    /// Код для `state.json`.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ru => "ru",
        }
    }

    /// Разбор кода из `state.json`; неизвестные значения дают английский.
    pub fn from_code(code: &str) -> Self {
        if code.eq_ignore_ascii_case("ru") {
            Lang::Ru
        } else {
            Lang::En
        }
    }

    /// Название языка на нём самом — так его и показываем в настройках.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Ru => "Русский",
        }
    }
}

/// 0 — английский, 1 — русский.
static CURRENT: AtomicU8 = AtomicU8::new(Lang::En as u8);

/// Текущий язык интерфейса.
pub fn current() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::Ru,
        _ => Lang::En,
    }
}

/// Устанавливает язык интерфейса.
pub fn set(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// Возвращает английский или русский вариант строки.
///
/// Строки задаются прямо в месте использования — так перевод остаётся рядом
/// с элементом интерфейса и не расходится с ним при правках.
pub fn tr(en: &'static str, ru: &'static str) -> &'static str {
    match current() {
        Lang::En => en,
        Lang::Ru => ru,
    }
}

#[cfg(test)]
mod tests {
    use super::{Lang, tr};

    #[test]
    fn codes_roundtrip() {
        assert_eq!(Lang::from_code("en"), Lang::En);
        assert_eq!(Lang::from_code("ru"), Lang::Ru);
        assert_eq!(Lang::from_code("RU"), Lang::Ru);
        assert_eq!(Lang::from_code("de"), Lang::En);
        assert_eq!(Lang::En.code(), "en");
        assert_eq!(Lang::Ru.code(), "ru");
    }

    #[test]
    fn tr_returns_variants() {
        // Глобальный язык в тестах не переключаем: другие тесты параллельно
        // проверяют автоимена плейлистов и рассчитывают на английский.
        assert_eq!(tr("Settings", "Настройки"), "Settings");
    }
}
