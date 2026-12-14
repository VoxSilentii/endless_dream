//! Окно YouTube: метаданные и скачивание одного аудио (этапы 1–2).
//!
//! Модуль — потомок `ui`, поэтому видит приватные поля `MusicPlayerApp`.
//! Вся работа с `yt-dlp` живёт в `crate::youtube`; здесь только состояние
//! окна, запуск фоновых потоков, прогресс и отрисовка результата. Скачанный
//! файл добавляется в текущий плейлист на UI-потоке после `Finished`.

use super::MusicPlayerApp;
use super::library_ops::DownloadIntegration;
use super::{ERROR_TEXT, LAVENDER, MUTED_TEXT, PRIMARY_TEXT};
use crate::i18n::tr;
use crate::youtube::{
    self, DownloadEvent, DownloadProgress, Metadata, VideoUrl, YtDlpLookup, YoutubeError,
};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Состояние окна YouTube. Живёт всё время работы приложения, как и остальные
/// модальные окна.
pub(super) struct YoutubeState {
    /// Открыто ли окно.
    pub(super) show: bool,
    /// Показывать ли затемнение фона под окном.
    show_backdrop: bool,
    /// Текст в поле ссылки.
    url_input: String,
    status: Status,
    download: DownloadStatus,
    /// Состояние поиска/проверки yt-dlp.
    tool: ToolState,
    /// Сохранённый путь к yt-dlp (из state.json или выбранный в сессии).
    saved_path: Option<PathBuf>,
    /// Нужно записать state.json после успешного ручного выбора.
    save_requested: bool,
    /// Поколение активного инструмента. Операции запоминают его при старте,
    /// чтобы запоздавший `NotInstalled` от старого запроса не сбросил новый
    /// успешно проверенный путь.
    tool_generation: u64,
}

/// Проверка инструмента кэшируется на сессию: `--version` не запускается
/// повторно на каждом кадре.
enum ToolState {
    /// Поиск ещё не запускался (окно ни разу не открывали).
    Unknown,
    Checking {
        receiver: Receiver<YtDlpLookup>,
        started: Instant,
        cancel: Arc<AtomicBool>,
    },
    Ready {
        path: PathBuf,
        /// Сохранённый путь не работает, но найден запасной вариант.
        stale_saved: Option<PathBuf>,
    },
    Missing {
        /// Ошибка проверки файла, выбранного вручную.
        error: Option<String>,
    },
    /// Проверяется файл, выбранный в диалоге.
    CheckingSelected {
        path: PathBuf,
        receiver: Receiver<Result<(), youtube::YtDlpError>>,
        started: Instant,
        cancel: Arc<AtomicBool>,
    },
}

impl ToolState {
    fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

enum Status {
    Idle,
    Loading {
        /// Флаг для фонового потока: выставить `true`, чтобы прервать yt-dlp.
        cancel: Arc<AtomicBool>,
        /// Результат придёт сюда; UI опрашивает канал каждый кадр.
        receiver: Receiver<Result<Metadata, YoutubeError>>,
        started: Instant,
        /// Проверенная canonical-ссылка: скачивание не зависит от того, что
        /// пользователь успел ввести в поле после получения метаданных.
        video: VideoUrl,
        /// Поток ещё не завершён — новый запуск запрещён до его конца.
        worker: thread::JoinHandle<()>,
        /// Поколение инструмента на момент запуска запроса.
        tool_generation: u64,
    },
    /// Отмена запрошена, но worker ещё не прислал результат. Состояние
    /// держит «замок» запуска, пока процесс и его дети не остановлены.
    Cancelling {
        receiver: Receiver<Result<Metadata, YoutubeError>>,
        started: Instant,
        worker: thread::JoinHandle<()>,
    },
    Ready {
        metadata: Metadata,
        /// Ссылка, по которой получены эти метаданные.
        video: VideoUrl,
        /// Обложка, уже загруженная в GPU. `None`, если скачать её не вышло.
        cover: Option<egui::TextureHandle>,
    },
    Failed(YoutubeError),
}

impl Status {
    fn is_busy(&self) -> bool {
        matches!(self, Self::Loading { .. } | Self::Cancelling { .. })
    }
}

/// Состояние скачивания. Отдельно от метаданных: превью остаётся видимым,
/// пока в фоне идёт загрузка.
enum DownloadStatus {
    Idle,
    Downloading {
        cancel: Arc<AtomicBool>,
        receiver: Receiver<DownloadEvent>,
        progress: Option<DownloadProgress>,
        started: Instant,
        /// Данные карточки, снятые при запуске: нужны для интеграции в
        /// плейлист даже после того, как окно перестанет показывать превью.
        title: String,
        artist: String,
        duration: Option<Duration>,
        worker: thread::JoinHandle<()>,
        /// Поколение инструмента на момент запуска скачивания.
        tool_generation: u64,
    },
    /// Отмена запрошена, worker ещё не прислал финальный результат.
    Cancelling {
        receiver: Receiver<DownloadEvent>,
        started: Instant,
        worker: thread::JoinHandle<()>,
    },
    Completed {
        path: PathBuf,
        integration: DownloadIntegration,
    },
    Failed(YoutubeError),
}

impl DownloadStatus {
    fn is_busy(&self) -> bool {
        matches!(self, Self::Downloading { .. } | Self::Cancelling { .. })
    }
}

/// Данные, снятые с карточки метаданных до запуска worker'а. Нужны, чтобы
/// не держать заимствование `self.status` во время изменения `self.download`.
struct DownloadRequest {
    video: VideoUrl,
    title: String,
    artist: String,
    duration: Option<Duration>,
    cover: Option<Vec<u8>>,
}

/// Успешно сохранённый файл и данные для добавления в плейлист.
pub(super) struct FinishedDownload {
    pub(super) path: PathBuf,
    pub(super) title: String,
    pub(super) artist: String,
    pub(super) duration: Option<Duration>,
}

impl Default for YoutubeState {
    fn default() -> Self {
        Self::new(None)
    }
}

impl YoutubeState {
    pub(super) fn new(saved_path: Option<PathBuf>) -> Self {
        Self {
            show: false,
            show_backdrop: true,
            url_input: String::new(),
            status: Status::Idle,
            download: DownloadStatus::Idle,
            tool: ToolState::Unknown,
            saved_path,
            save_requested: false,
            tool_generation: 0,
        }
    }

    fn bump_tool_generation(&mut self) {
        self.tool_generation = self.tool_generation.wrapping_add(1);
    }

    /// Сохранённый/выбранный путь к yt-dlp для записи в state.json.
    pub(super) fn saved_path(&self) -> Option<&Path> {
        self.saved_path.as_deref()
    }

    /// Открывает окно. Поле ссылки и предыдущий результат сохраняются, чтобы
    /// случайно закрытое окно можно было открыть снова без потери данных.
    /// Поиск yt-dlp запускается один раз за сессию в фоне.
    pub(super) fn open(&mut self) {
        self.show = true;
        self.show_backdrop = true;
        if matches!(self.tool, ToolState::Unknown) {
            self.start_lookup();
        }
    }

    /// Запускает фоновый поиск yt-dlp по приоритетам. Результат придёт в
    /// канал и будет применён на UI-потоке без блокировки кадра.
    fn start_lookup(&mut self) {
        self.bump_tool_generation();
        let saved = self.saved_path.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = youtube::lookup_ytdlp(saved.as_deref(), &worker_cancel);
            let _ = sender.send(result);
        });
        self.tool = ToolState::Checking {
            receiver,
            started: Instant::now(),
            cancel,
        };
    }

    /// Запускает фоновую проверку файла, выбранного через диалог.
    fn start_selected_check(&mut self, path: PathBuf) {
        self.bump_tool_generation();
        let worker_path = path.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = youtube::adopt_ytdlp_cancellable(&worker_path, &worker_cancel);
            let _ = sender.send(result);
        });
        self.tool = ToolState::CheckingSelected {
            path,
            receiver,
            started: Instant::now(),
            cancel,
        };
    }

    /// Отменяет незавершённую проверку инструмента при закрытии окна и
    /// сбрасывает её состояние. Результат старого потока будет отброшен:
    /// receiver уничтожается, а отменённая проверка не пишет кэш.
    fn cancel_tool_check(&mut self) {
        let cancel = match &self.tool {
            ToolState::Checking { cancel, .. }
            | ToolState::CheckingSelected { cancel, .. } => Some(Arc::clone(cancel)),
            _ => None,
        };
        if let Some(cancel) = cancel {
            cancel.store(true, Ordering::SeqCst);
            youtube::clear_ytdlp_cache();
            self.tool = ToolState::Unknown;
            self.save_requested = false;
            self.bump_tool_generation();
        }
    }

    /// Забирает запрос на сохранение, выставленный после ручного выбора.
    pub(super) fn take_save_request(&mut self) -> bool {
        std::mem::take(&mut self.save_requested)
    }

    /// Инструмент перестал запускаться уже во время сессии.
    fn note_not_installed(&mut self) {
        youtube::clear_ytdlp_cache();
        self.bump_tool_generation();
        self.tool = ToolState::Missing { error: None };
    }

    /// Короткое предупреждение, если сохранённый путь сломан, но найден
    /// запасной рабочий вариант.
    fn render_stale_tool_warning(&mut self, ui: &mut egui::Ui, scale: f32) {
        let Some((path, stale)) = (match &self.tool {
            ToolState::Ready {
                path,
                stale_saved: Some(stale),
            } => Some((path.clone(), stale.clone())),
            _ => None,
        }) else {
            return;
        };

        ui.label(
            egui::RichText::new(tr(
                "The saved yt-dlp path no longer works:",
                "Сохранённый путь к yt-dlp больше не работает:",
            ))
            .size(11.5 * scale)
            .color(ERROR_TEXT),
        );
        ui.label(
            egui::RichText::new(stale.display().to_string())
                .size(11.0 * scale)
                .color(MUTED_TEXT),
        );
        ui.label(
            egui::RichText::new(format!(
                "{} {}",
                tr("Using:", "Используется:"),
                path.display()
            ))
            .size(11.0 * scale)
            .color(MUTED_TEXT),
        );
        if ui
            .button(tr(
                "Choose another yt-dlp.exe",
                "Выбрать другой yt-dlp.exe",
            ))
            .clicked()
        {
            self.choose_file();
        }
        ui.add_space(8.0);
    }

    /// Панель вместо полей ссылки, пока yt-dlp проверяется или не найден.
    fn render_tool_panel(&mut self, ui: &mut egui::Ui, scale: f32) {
        let mut choose_clicked = false;

        match &self.tool {
            ToolState::Unknown => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(tr(
                            "Checking yt-dlp...",
                            "Проверка yt-dlp...",
                        ))
                        .size(12.5 * scale)
                        .color(MUTED_TEXT),
                    );
                });
            }
            ToolState::Checking { started, .. } => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {:.0}s",
                            tr("Checking yt-dlp...", "Проверка yt-dlp..."),
                            started.elapsed().as_secs_f32()
                        ))
                        .size(12.5 * scale)
                        .color(MUTED_TEXT),
                    );
                });
            }
            ToolState::CheckingSelected { path, started, .. } => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {:.0}s",
                            tr(
                                "Checking the selected file...",
                                "Проверка выбранного файла..."
                            ),
                            started.elapsed().as_secs_f32()
                        ))
                        .size(12.5 * scale)
                        .color(MUTED_TEXT),
                    );
                });
                ui.label(
                    egui::RichText::new(path.display().to_string())
                        .size(11.0 * scale)
                        .color(MUTED_TEXT),
                );
            }
            ToolState::Ready { .. } => {}
            ToolState::Missing { error } => {
                ui.label(
                    egui::RichText::new(tr(
                        "yt-dlp was not found. Endless Dream needs it to get YouTube info and download audio.",
                        "yt-dlp не найден. Он нужен Endless Dream для получения информации с YouTube и скачивания аудио.",
                    ))
                    .size(12.5 * scale)
                    .color(PRIMARY_TEXT),
                );

                if let Some(saved) = &self.saved_path {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(tr(
                            "The saved yt-dlp path no longer works:",
                            "Сохранённый путь к yt-dlp больше не работает:",
                        ))
                        .size(11.5 * scale)
                        .color(ERROR_TEXT),
                    );
                    ui.label(
                        egui::RichText::new(saved.display().to_string())
                            .size(11.0 * scale)
                            .color(MUTED_TEXT),
                    );
                }

                if let Some(error) = error {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(tr(
                            "The selected file did not pass the check:",
                            "Выбранный файл не прошёл проверку:",
                        ))
                        .size(11.5 * scale)
                        .color(ERROR_TEXT),
                    );
                    ui.label(
                        egui::RichText::new(error.as_str())
                            .size(11.0 * scale)
                            .color(MUTED_TEXT),
                    );
                }

                ui.add_space(10.0);
                choose_clicked = ui
                    .button(tr("Choose yt-dlp.exe", "Выбрать yt-dlp.exe"))
                    .clicked();

                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(tr(
                        "Official download page:",
                        "Официальная страница загрузки:",
                    ))
                    .size(11.5 * scale)
                    .color(MUTED_TEXT),
                );
                ui.hyperlink_to(
                    "https://github.com/yt-dlp/yt-dlp/releases/latest",
                    "https://github.com/yt-dlp/yt-dlp/releases/latest",
                );
            }
        }

        if choose_clicked {
            self.choose_file();
        }
        if matches!(self.tool, ToolState::Unknown) {
            self.start_lookup();
        }
    }

    /// Стандартный диалог выбора `yt-dlp.exe`. Файл проверяется уже после
    /// закрытия диалога в фоновом потоке, поэтому UI не зависает.
    fn choose_file(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .set_title(tr("Choose yt-dlp.exe", "Выбрать yt-dlp.exe"))
            .add_filter("yt-dlp.exe", &["exe"])
            .add_filter(
                tr("Executable files (.exe)", "Исполняемые файлы (.exe)"),
                &["exe"],
            );
        if let Some(dir) = self
            .saved_path
            .as_deref()
            .and_then(Path::parent)
            .filter(|dir| dir.is_dir())
        {
            dialog = dialog.set_directory(dir);
        }

        let Some(path) = dialog.pick_file() else {
            return;
        };
        let path = std::path::absolute(&path).unwrap_or(path);
        self.start_selected_check(path);
    }

    /// Есть ли незавершённый worker. Пока он жив, новый запуск запрещён:
    /// иначе два yt-dlp могли бы одновременно работать и гонять общий temp.
    /// Скачивание и получение метаданных считаются одним общим «замком».
    fn is_busy(&self) -> bool {
        self.status.is_busy() || self.download.is_busy()
    }

    /// Отменяет текущий запрос метаданных. Фоновый поток увидит флаг в течение
    /// ~50 мс и завершит yt-dlp; окно переходит в `Cancelling` и ждёт реального
    /// завершения worker'а, а не притворяется свободным.
    fn cancel(&mut self) {
        let status = std::mem::replace(&mut self.status, Status::Idle);
        self.status = match status {
            Status::Loading {
                cancel,
                receiver,
                started,
                worker,
                ..
            } => {
                cancel.store(true, Ordering::Relaxed);
                Status::Cancelling {
                    receiver,
                    started,
                    worker,
                }
            }
            other => other,
        };
    }

    /// Отменяет скачивание так же ограниченно, как и метаданные.
    fn cancel_download(&mut self) {
        let status = std::mem::replace(&mut self.download, DownloadStatus::Idle);
        self.download = match status {
            DownloadStatus::Downloading {
                cancel,
                receiver,
                started,
                worker,
                ..
            } => {
                cancel.store(true, Ordering::Relaxed);
                DownloadStatus::Cancelling {
                    receiver,
                    started,
                    worker,
                }
            }
            other => other,
        };
    }

    /// Проверяет ссылку и запускает фоновый запрос.
    fn start(&mut self, input: &str) {
        if self.is_busy() {
            return;
        }

        let video = match youtube::parse_video_url(input) {
            Ok(video) => video,
            Err(error) => {
                self.status = Status::Failed(error);
                return;
            }
        };

        // Результат предыдущего скачивания относится к другому видео.
        self.download = DownloadStatus::Idle;

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_video = video.clone();
        let (sender, receiver) = mpsc::channel();

        let worker = thread::spawn(move || {
            let result = youtube::fetch_metadata(&worker_video, &worker_cancel);
            // Если окно закрыли и receiver уже уничтожен — это нормально.
            let _ = sender.send(result);
        });

        self.status = Status::Loading {
            cancel,
            receiver,
            started: Instant::now(),
            video,
            worker,
            tool_generation: self.tool_generation,
        };
    }

    /// Запускает скачивание уже проверенного видео. Параллельный worker
    /// невозможен: `is_busy` проверяется до создания потока.
    fn start_download(&mut self, request: DownloadRequest) {
        if self.is_busy() {
            return;
        }

        let DownloadRequest {
            video,
            title,
            artist,
            duration,
            cover,
        } = request;
        let worker_title = title.clone();
        let worker_artist = artist.clone();

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();

        let worker = thread::spawn(move || {
            let result = youtube::download_audio(
                &video,
                &worker_title,
                &worker_artist,
                cover,
                &worker_cancel,
                &sender,
            );
            let _ = sender.send(DownloadEvent::Finished(result));
        });

        self.download = DownloadStatus::Downloading {
            cancel,
            receiver,
            progress: None,
            started: Instant::now(),
            title,
            artist,
            duration,
            worker,
            tool_generation: self.tool_generation,
        };
    }

    /// Закрывает окно и останавливает незавершённые фоновые операции.
    fn close(&mut self) {
        self.show = false;
        self.cancel();
        self.cancel_download();
        self.cancel_tool_check();
        // Превью и метаданные больше не нужны после ручного закрытия окна:
        // освобождаем Status::Ready (Metadata, CoverImage и TextureHandle).
        if matches!(&self.status, Status::Ready { .. }) {
            self.status = Status::Idle;
        }
    }

    /// Сообщает окну, удалось ли добавить скачанный трек в плейлист.
    pub(super) fn complete_download(&mut self, integration: DownloadIntegration) {
        if let DownloadStatus::Completed {
            integration: slot, ..
        } = &mut self.download
        {
            *slot = integration;
        }
    }

    /// Сбрасывает форму YouTube после успешного добавления трека:
    /// очищает ссылку, превью, обложку, прогресс и статус завершения.
    /// Окно остаётся открытым, найденный yt-dlp и сохранённый путь не трогаются.
    pub(super) fn reset_after_success(&mut self) -> bool {
        if self.status.is_busy() || self.download.is_busy() {
            return false;
        }
        self.url_input.clear();
        self.status = Status::Idle;
        self.download = DownloadStatus::Idle;
        self.show_backdrop = false;
        true
    }

    /// Останавливает оба worker'а при выходе приложения. Ожидание ограничено:
    /// yt-dlp убивается, а если поток почему-то не успел, его дескрипторы
    /// всё равно закроет ОС при завершении процесса.
    pub(super) fn shutdown(&mut self) {
        self.cancel();
        self.cancel_download();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let metadata_done = match &self.status {
                Status::Cancelling { worker, .. } => worker.is_finished(),
                _ => true,
            };
            let download_done = match &self.download {
                DownloadStatus::Cancelling { worker, .. } => worker.is_finished(),
                _ => true,
            };

            if (metadata_done && download_done) || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Забирает готовые результаты, не блокируя UI-поток. Для успешного
    /// скачивания возвращает путь и данные карточки: интеграцию в плейлист
    /// выполняет вызывающий код на UI-потоке.
    fn poll(&mut self, ctx: &egui::Context) -> Option<FinishedDownload> {
        if !self.show {
            // Окно закрыли во время работы — не оставляем yt-dlp работать.
            // Но poll продолжает опрашивать `Cancelling`, пока worker реально
            // не остановится.
            if matches!(self.status, Status::Loading { .. }) {
                self.cancel();
            }
            if matches!(self.download, DownloadStatus::Downloading { .. }) {
                self.cancel_download();
            }
        }

        self.poll_tool(ctx);
        self.poll_metadata(ctx);
        self.poll_download(ctx)
    }

    /// Опрашивает фоновую проверку yt-dlp. Здесь же успешный ручной выбор
    /// сохраняется в состояние и помечается для записи в state.json.
    fn poll_tool(&mut self, ctx: &egui::Context) {
        match &self.tool {
            ToolState::Checking { receiver, .. } => match receiver.try_recv() {
                Ok(YtDlpLookup::Ready(tool)) => {
                    self.tool = ToolState::Ready {
                        path: tool.path,
                        stale_saved: tool.stale_saved,
                    };
                }
                Ok(YtDlpLookup::Missing(missing)) => {
                    if let Some(saved) = missing.saved_path {
                        self.saved_path = Some(saved);
                    }
                    self.tool = ToolState::Missing { error: None };
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                Err(TryRecvError::Disconnected) => {
                    self.tool = ToolState::Missing {
                        error: Some(tr(
                            "yt-dlp check stopped unexpectedly",
                            "Проверка yt-dlp прервалась неожиданно",
                        ).to_string()),
                    };
                }
            },
            ToolState::CheckingSelected { path, receiver, .. } => {
                match receiver.try_recv() {
                    Ok(Ok(())) => {
                        let path = path.clone();
                        self.saved_path = Some(path.clone());
                        self.tool = ToolState::Ready {
                            path,
                            stale_saved: None,
                        };
                        // Путь выбран вручную — сразу просим сохранить state.json.
                        self.save_requested = true;
                    }
                    Ok(Err(error)) => {
                        let details = format!("{} — {}", path.display(), error.details);
                        self.tool = ToolState::Missing {
                            error: Some(details),
                        };
                    }
                    Err(TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(100));
                    }
                    Err(TryRecvError::Disconnected) => {
                        self.tool = ToolState::Missing {
                            error: Some(tr(
                                "yt-dlp check stopped unexpectedly",
                                "Проверка yt-dlp прервалась неожиданно",
                            ).to_string()),
                        };
                    }
                }
            }
            _ => {}
        }
    }

    fn poll_metadata(&mut self, ctx: &egui::Context) {
        if let Status::Loading {
            cancel,
            receiver,
            video,
            tool_generation: request_generation,
            ..
        } = &self.status
        {
            let request_generation = *request_generation;
            match receiver.try_recv() {
                Ok(Ok(metadata)) => {
                    let cover = metadata.cover.as_ref().map(|cover| {
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [cover.width as usize, cover.height as usize],
                            &cover.rgba,
                        );
                        ctx.load_texture(
                            format!("youtube_cover_{}", metadata.id),
                            image,
                            egui::TextureOptions::LINEAR,
                        )
                    });
                    self.status = Status::Ready {
                        metadata,
                        video: video.clone(),
                        cover,
                    };
                }
                Ok(Err(YoutubeError::Cancelled)) => {
                    self.status = Status::Idle;
                }
                Ok(Err(YoutubeError::NotInstalled)) => {
                    // Файл мог исчезнуть уже после успешной проверки:
                    // возвращаем окно в режим выбора инструмента. Но если
                    // запрос запускался со старым инструментом, а пользователь
                    // уже проверил новый путь, запоздавшую ошибку игнорируем.
                    if request_generation == self.tool_generation {
                        self.note_not_installed();
                    }
                    self.status = Status::Idle;
                }
                Ok(Err(error)) => {
                    self.status = Status::Failed(error);
                }
                Err(TryRecvError::Empty) => {
                    if cancel.load(Ordering::Relaxed) {
                        self.cancel();
                    } else {
                        // Пока поток работает, окно должно обновлять spinner и
                        // вовремя заметить результат, даже если мышь неподвижна.
                        ctx.request_repaint_after(Duration::from_millis(100));
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.status = Status::Failed(YoutubeError::ProcessFailed(
                        "yt-dlp worker stopped unexpectedly".to_string(),
                    ));
                }
            }
            return;
        }

        if let Status::Cancelling { receiver, .. } = &self.status {
            match receiver.try_recv() {
                // Результат после отмены уже не нужен: worker завершился,
                // запуск снова разрешён.
                Ok(_) | Err(TryRecvError::Disconnected) => self.status = Status::Idle,
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
        }
    }

    fn poll_download(&mut self, ctx: &egui::Context) -> Option<FinishedDownload> {
        let mut latest_progress = None;
        let mut finished = None;
        let mut disconnected = false;
        let mut was_downloading = false;

        if let DownloadStatus::Downloading { receiver, .. } = &self.download {
            was_downloading = true;
            loop {
                match receiver.try_recv() {
                    Ok(DownloadEvent::Progress(progress)) => {
                        latest_progress = Some(progress);
                    }
                    Ok(DownloadEvent::Finished(result)) => {
                        finished = Some(result);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        if let Some(progress) = latest_progress
            && let DownloadStatus::Downloading {
                progress: slot, ..
            } = &mut self.download
        {
            *slot = Some(progress);
        }

        if let Some(result) = finished {
            return self.finish_download(result);
        }

        if disconnected {
            self.download = DownloadStatus::Failed(YoutubeError::ProcessFailed(
                "download worker stopped unexpectedly".to_string(),
            ));
            return None;
        }

        if was_downloading {
            // Прогресс должен обновляться, даже если мышь неподвижна.
            ctx.request_repaint_after(Duration::from_millis(100));
            return None;
        }

        if let DownloadStatus::Cancelling { receiver, .. } = &self.download {
            match receiver.try_recv() {
                // Результат после отмены не нужен: файл (если успел
                // сохраниться) остаётся в Downloads, плейлист не меняем.
                Ok(_) | Err(TryRecvError::Disconnected) => {
                    self.download = DownloadStatus::Idle;
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
        }

        None
    }

    fn finish_download(
        &mut self,
        result: Result<PathBuf, YoutubeError>,
    ) -> Option<FinishedDownload> {
        match result {
            Ok(path) => {
                let (title, artist, duration) = match &self.download {
                    DownloadStatus::Downloading {
                        title,
                        artist,
                        duration,
                        ..
                    } => (title.clone(), artist.clone(), *duration),
                    _ => (String::new(), String::new(), None),
                };
                self.download = DownloadStatus::Completed {
                    path: path.clone(),
                    integration: DownloadIntegration::KeptInDownloads,
                };
                Some(FinishedDownload {
                    path,
                    title,
                    artist,
                    duration,
                })
            }
            Err(YoutubeError::Cancelled) => {
                self.download = DownloadStatus::Idle;
                None
            }
            Err(YoutubeError::NotInstalled) => {
                let request_generation = match &self.download {
                    DownloadStatus::Downloading {
                        tool_generation, ..
                    } => Some(*tool_generation),
                    _ => None,
                };
                if request_generation == Some(self.tool_generation) {
                    self.note_not_installed();
                }
                self.download = DownloadStatus::Idle;
                None
            }
            Err(error) => {
                self.download = DownloadStatus::Failed(error);
                None
            }
        }
    }
}

impl MusicPlayerApp {
    /// Опрашивает фоновые запросы; вызывается каждый кадр рядом с обложками.
    /// Интеграция в плейлист выполняется здесь, на UI-потоке, а не в worker'е.
    pub(super) fn update_youtube(&mut self, ctx: &egui::Context) {
        let finished = self.youtube.poll(ctx);
        if self.youtube.take_save_request() {
            self.save_state_if_changed();
        }
        if let Some(finished) = finished {
            let integration = self.add_downloaded_track(
                &finished.path,
                &finished.title,
                &finished.artist,
                finished.duration,
            );
            self.youtube.complete_download(integration);

            // Успешная загрузка завершает сценарий: окно остаётся открытым,
            // но форма сбрасывается для ввода следующей ссылки, а затемнение
            // убирается. `KeptInDownloads` не сбрасываем — пользователь должен
            // увидеть, почему плейлист не изменился.
            if should_reset_youtube_after(integration)
                && self.youtube.reset_after_success()
            {
                // Окно уже нарисовано в этом кадре вместе с затемнением;
                // просим ещё один кадр, чтобы слой убрался без ввода.
                ctx.request_repaint();
            }
        }
    }

    /// Окно YouTube: поле ссылки, кнопка получения и карточка результата.
    pub(super) fn render_youtube_window(&mut self, ctx: &egui::Context) {
        if !self.youtube.show {
            return;
        }

        let scale = self.ui_scale();
        let frame = Self::settings_window_frame(scale);

        // Затемнение фона, как у окна настроек. Если настройки уже затемнили
        // фон, второй слой не рисуем, чтобы экран не становился почти чёрным.
        if self.youtube.show_backdrop && !self.show_settings && !self.pending_tray_warning {
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::new("youtube_dim_backdrop"),
            ))
            .rect_filled(
                ctx.content_rect(),
                egui::CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 160),
            );
        }

        let mut open = true;
        let mut close_clicked = false;
        let (default_window_width, max_window_width, max_window_height) = youtube_window_size(
            ctx.content_rect().width(),
            ctx.content_rect().height(),
            scale,
        );

        egui::Window::new(tr("YouTube", "YouTube"))
            .collapsible(false)
            .resizable(false)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(default_window_width)
            .max_width(max_window_width)
            .max_height(max_window_height)
            .frame(frame)
            .open(&mut open)
            .show(ctx, |ui| {
                let state = &mut self.youtube;

                // Тёмная тема модального окна — как в настройках.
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

                let available_height = finite_size(ui.available_height(), 1.0);
                let preview_max_height = preview_height_limit(available_height, scale);
                egui::ScrollArea::vertical()
                    .id_salt("youtube_window_scroll")
                    .auto_shrink([false, false])
                    .max_height(available_height)
                    .show(ui, |ui| {
                if state.tool.is_ready() {
                    state.render_stale_tool_warning(ui, scale);

                    ui.label(
                        egui::RichText::new(tr("Video link:", "Ссылка на видео:"))
                            .size(13.0 * scale)
                            .color(MUTED_TEXT),
                    );
                    ui.add_space(4.0);

                    let input_width = finite_size(ui.available_width(), 1.0);
                    let text_response = ui.add(
                        egui::TextEdit::singleline(&mut state.url_input)
                            .hint_text("https://www.youtube.com/watch?v=...")
                            .desired_width(input_width),
                    );

                    let busy = state.is_busy();
                    let enter_pressed = text_response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter));

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let busy_label = match &state.status {
                            Status::Loading { started, .. } => Some((
                                tr("Loading...", "Загрузка..."),
                                started.elapsed(),
                            )),
                            Status::Cancelling { started, .. } => Some((
                                tr("Cancelling...", "Отмена..."),
                                started.elapsed(),
                            )),
                            _ => None,
                        };

                        if let Some((label, elapsed)) = busy_label {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new(format!(
                                    "{label} {:.0}s",
                                    elapsed.as_secs_f32()
                                ))
                                .size(12.5 * scale)
                                .color(MUTED_TEXT),
                            );
                            // Пока worker не завершился, повторный Cancel и новый
                            // запуск недоступны.
                            if matches!(state.status, Status::Loading { .. })
                                && ui.button(tr("Cancel", "Отмена")).clicked()
                            {
                                state.cancel();
                            }
                        } else {
                            let can_fetch = !state.url_input.trim().is_empty();
                            let clicked = ui
                                .add_enabled(
                                    can_fetch && !busy,
                                    egui::Button::new(tr(
                                        "Get video info",
                                        "Получить информацию",
                                    )),
                                )
                                .clicked();
                            if (clicked || enter_pressed) && can_fetch && !busy {
                                let input = state.url_input.clone();
                                state.start(&input);
                            }
                        }
                    });

                    render_result(ui, &state.status, scale, preview_max_height);

                    let download_request = if let Status::Ready {
                        metadata, video, ..
                    } = &state.status
                    {
                        let can_download = !state.download.is_busy();
                        let clicked = ui
                            .add_enabled(
                                can_download,
                                egui::Button::new(tr("Download audio", "Скачать аудио")),
                            )
                            .clicked();
                        if clicked && can_download {
                            Some(DownloadRequest {
                                video: video.clone(),
                                title: metadata.title.clone(),
                                artist: metadata
                                    .artist
                                    .clone()
                                    .unwrap_or_else(|| "Unknown Artist".to_string()),
                                duration: metadata.duration,
                                cover: metadata
                                    .cover
                                    .as_ref()
                                    .map(|cover| cover.bytes.clone()),
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    if let Some(request) = download_request {
                        state.start_download(request);
                    }

                    if render_download_status(ui, &state.download, scale) {
                        state.cancel_download();
                    }
                } else {
                    state.render_tool_panel(ui, scale);
                }

                ui.add_space(10.0);
                if ui.button(tr("Close", "Закрыть")).clicked() {
                    close_clicked = true;
                }
                    });
            });

        if !open || close_clicked {
            self.youtube.close();
            // Окно и backdrop уже нарисованы в этом кадре: гарантируем
            // следующий кадр без затемнения, не дожидаясь ввода.
            ctx.request_repaint();
        }
    }
}

/// Приводит размер к конечному положительному значению.
fn finite_size(value: f32, fallback: f32) -> f32 {
    let fallback = if fallback.is_finite() && fallback > 0.0 {
        fallback
    } else {
        1.0
    };
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

/// Ограничивает окно YouTube текущей доступной областью приложения.
/// Возвращает (желаемая ширина, максимальная ширина, максимальная высота).
fn youtube_window_size(
    available_width: f32,
    available_height: f32,
    scale: f32,
) -> (f32, f32, f32) {
    let scale = finite_size(scale, 1.0);
    let margin = finite_size(12.0 * scale, 12.0);
    let max_width = finite_size(available_width - margin * 2.0, 1.0);
    let max_height = finite_size(available_height - margin * 2.0, 1.0);
    let default_width = finite_size((420.0 * scale).min(max_width), 1.0);
    (default_width, max_width, max_height)
}

/// Высота, доступная превью с запасом под ссылку, кнопки и сообщения.
fn preview_height_limit(available_height: f32, scale: f32) -> f32 {
    let available = finite_size(available_height, 1.0);
    let scale = finite_size(scale, 1.0);
    let reserved = finite_size(180.0 * scale, 180.0);
    let minimum = finite_size((64.0 * scale).min(available), 1.0);
    finite_size((available - reserved).max(minimum), 1.0)
}

/// Вписывает превью в max_width x max_height с сохранением пропорций,
/// без увеличения сверх исходного размера и без нулевых/NaN размеров.
fn fit_preview_size(
    natural: egui::Vec2,
    max_width: f32,
    max_height: f32,
) -> egui::Vec2 {
    let natural_width = finite_size(natural.x, 1.0);
    let natural_height = finite_size(natural.y, 1.0);
    let max_width = finite_size(max_width, 1.0);
    let max_height = finite_size(max_height, 1.0);
    let scale = (max_width / natural_width)
        .min(max_height / natural_height)
        .min(1.0);
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        0.0
    };
    let width = finite_size(natural_width * scale, 1.0).min(max_width);
    let height = finite_size(natural_height * scale, 1.0).min(max_height);
    egui::vec2(width, height)
}

fn render_result(
    ui: &mut egui::Ui,
    status: &Status,
    scale: f32,
    preview_max_height: f32,
) {
    match status {
        Status::Idle | Status::Loading { .. } | Status::Cancelling { .. } => {}
        Status::Ready {
            metadata, cover, ..
        } => {
            ui.add_space(12.0);

            if let Some(texture) = cover {
                let natural = texture.size_vec2();
                let available_width = finite_size(ui.available_width(), 1.0);
                let max_width = finite_size((360.0 * scale).min(available_width), 1.0);
                let size = fit_preview_size(natural, max_width, preview_max_height);
                ui.add(egui::Image::new((texture.id(), size)));
                ui.add_space(8.0);
            }

            ui.label(
                egui::RichText::new(&metadata.title)
                    .size(17.0 * scale)
                    .strong()
                    .color(PRIMARY_TEXT),
            );
            if let Some(artist) = &metadata.artist {
                ui.label(
                    egui::RichText::new(artist)
                        .size(13.0 * scale)
                        .color(LAVENDER),
                );
            }
            if let Some(duration) = metadata.duration {
                ui.label(
                    egui::RichText::new(crate::library::format_duration(duration))
                        .size(13.0 * scale)
                        .color(MUTED_TEXT),
                );
            }
        }
        Status::Failed(error) => render_error(ui, error, scale),
    }
}

fn render_error(ui: &mut egui::Ui, error: &YoutubeError, scale: f32) {
    render_error_with_title(ui, error.title(), error, scale);
}

fn render_error_with_title(
    ui: &mut egui::Ui,
    title: &str,
    error: &YoutubeError,
    scale: f32,
) {
    ui.add_space(12.0);
    ui.label(
        egui::RichText::new(title)
            .size(14.0 * scale)
            .color(ERROR_TEXT),
    );

    if let Some(details) = error.details() {
        if !details.is_empty() {
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(details)
                    .size(11.0 * scale)
                    .color(MUTED_TEXT),
            );
        }
    }
    if let Some(hint) = error.hint() {
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(hint)
                .size(12.0 * scale)
                .color(MUTED_TEXT),
        );
    }
}

/// Рисует состояние скачивания. Возвращает `true`, если пользователь нажал
/// «Отменить»: отмена меняет состояние `YoutubeState`, поэтому выполняется
/// вызывающим кодом, а не этой чистой функцией отрисовки.
/// Сбрасывать ли форму YouTube после успешного завершения скачивания.
/// `KeptInDownloads` намеренно оставляет форму и сообщение как есть.
fn should_reset_youtube_after(integration: DownloadIntegration) -> bool {
    matches!(
        integration,
        DownloadIntegration::Added | DownloadIntegration::AlreadyPresent
    )
}

fn render_download_status(ui: &mut egui::Ui, status: &DownloadStatus, scale: f32) -> bool {
    match status {
        DownloadStatus::Idle => false,
        DownloadStatus::Downloading {
            progress,
            started,
            ..
        } => {
            ui.add_space(10.0);

            match progress.and_then(|progress| progress.fraction()) {
                Some(fraction) => {
                    let available = ui.available_width();
                    let width = if available.is_finite() {
                        available.max(96.0)
                    } else {
                        96.0
                    };
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .show_percentage()
                            .desired_width(width),
                    );
                }
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new(tr(
                                "Downloading...",
                                "Скачивание...",
                            ))
                            .size(12.5 * scale)
                            .color(MUTED_TEXT),
                        );
                    });
                }
            }

            if let Some(progress) = progress {
                if let Some(speed) = progress.speed {
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.1} MB/s",
                            speed / (1024.0 * 1024.0)
                        ))
                        .size(11.5 * scale)
                        .color(MUTED_TEXT),
                    );
                }
                if let Some(eta) = progress.eta {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {}",
                            tr("Time left:", "Осталось:"),
                            crate::library::format_duration(Duration::from_secs(eta))
                        ))
                        .size(11.5 * scale)
                        .color(MUTED_TEXT),
                    );
                }
            }

            ui.label(
                egui::RichText::new(format!(
                    "{} {:.0}s",
                    tr("Elapsed:", "Прошло:"),
                    started.elapsed().as_secs_f32()
                ))
                .size(11.5 * scale)
                .color(MUTED_TEXT),
            );

            ui.add_space(4.0);
            ui.button(tr("Cancel download", "Отменить скачивание"))
                .clicked()
        }
        DownloadStatus::Cancelling { started, .. } => {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    egui::RichText::new(format!(
                        "{} {:.0}s",
                        tr("Cancelling...", "Отмена..."),
                        started.elapsed().as_secs_f32()
                    ))
                    .size(12.5 * scale)
                    .color(MUTED_TEXT),
                );
            });
            false
        }
        DownloadStatus::Completed { path, integration } => {
            ui.add_space(10.0);
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            ui.label(
                egui::RichText::new(format!(
                    "{} {name}",
                    tr("Saved to Downloads:", "Сохранено в Загрузки:")
                ))
                .size(12.5 * scale)
                .color(PRIMARY_TEXT),
            );

            let message = match integration {
                DownloadIntegration::Added => tr(
                    "Added to the current playlist.",
                    "Добавлено в текущий плейлист.",
                ),
                DownloadIntegration::AlreadyPresent => tr(
                    "This track is already in the playlist.",
                    "Этот трек уже есть в плейлисте.",
                ),
                DownloadIntegration::KeptInDownloads => tr(
                    "The file stays in Downloads; the playlist was not changed.",
                    "Файл остался в Загрузках; плейлист не изменён.",
                ),
            };
            ui.label(
                egui::RichText::new(message)
                    .size(12.0 * scale)
                    .color(LAVENDER),
            );
            false
        }
        DownloadStatus::Failed(error) => {
            render_error_with_title(ui, download_error_title(error), error, scale);
            false
        }
    }
}

/// Для ошибок сохранения `ProcessFailed` означает не «нет информации о
/// видео», а сбой файловой операции/самого yt-dlp при скачивании.
fn download_error_title(error: &YoutubeError) -> &'static str {
    match error {
        YoutubeError::ProcessFailed(_) => tr(
            "Could not save the download",
            "Не удалось сохранить загрузку",
        ),
        _ => error.title(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::youtube::{CoverImage, Metadata};

    const ID: &str = "dQw4w9WgXcQ";

    fn metadata() -> Metadata {
        Metadata {
            id: ID.to_string(),
            title: "Test video".to_string(),
            artist: None,
            duration: None,
            cover: None,
        }
    }

    fn video() -> VideoUrl {
        VideoUrl {
            id: ID.to_string(),
            url: format!("https://www.youtube.com/watch?v={ID}"),
        }
    }

    fn loading() -> (
        Status,
        mpsc::Sender<Result<Metadata, YoutubeError>>,
        Arc<AtomicBool>,
    ) {
        loading_with_generation(0)
    }

    fn loading_with_generation(
        tool_generation: u64,
    ) -> (
        Status,
        mpsc::Sender<Result<Metadata, YoutubeError>>,
        Arc<AtomicBool>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let status = Status::Loading {
            cancel: Arc::clone(&cancel),
            receiver,
            started: Instant::now(),
            video: video(),
            worker: thread::spawn(|| {}),
            tool_generation,
        };
        (status, sender, cancel)
    }

    fn downloading() -> (
        DownloadStatus,
        mpsc::Sender<DownloadEvent>,
        Arc<AtomicBool>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let status = DownloadStatus::Downloading {
            cancel: Arc::clone(&cancel),
            receiver,
            progress: None,
            started: Instant::now(),
            title: "Test video".to_string(),
            artist: "Artist".to_string(),
            duration: Some(Duration::from_secs(212)),
            worker: thread::spawn(|| {}),
            tool_generation: 0,
        };
        (status, sender, cancel)
    }

    fn request() -> DownloadRequest {
        DownloadRequest {
            video: video(),
            title: "Test video".to_string(),
            artist: "Artist".to_string(),
            duration: Some(Duration::from_secs(212)),
            cover: None,
        }
    }

    fn state(status: Status) -> YoutubeState {
        YoutubeState {
            show: true,
            show_backdrop: true,
            url_input: String::new(),
            status,
            download: DownloadStatus::Idle,
            tool: ToolState::Ready {
                path: PathBuf::from("yt-dlp.exe"),
                stale_saved: None,
            },
            saved_path: None,
            save_requested: false,
            tool_generation: 0,
        }
    }

    fn state_with_download(download: DownloadStatus) -> YoutubeState {
        YoutubeState {
            show: true,
            show_backdrop: true,
            url_input: String::new(),
            status: Status::Idle,
            download,
            tool: ToolState::Ready {
                path: PathBuf::from("yt-dlp.exe"),
                stale_saved: None,
            },
            saved_path: None,
            save_requested: false,
            tool_generation: 0,
        }
    }

    fn ready_state() -> YoutubeState {
        state(Status::Ready {
            metadata: metadata(),
            video: video(),
            cover: None,
        })
    }

    #[test]
    fn cancel_moves_loading_to_cancelling_and_blocks_new_start() {
        let (status, _sender, cancel) = loading();
        let mut state = state(status);

        assert!(state.is_busy());
        state.cancel();

        assert!(matches!(state.status, Status::Cancelling { .. }));
        assert!(cancel.load(Ordering::Relaxed));
        assert!(state.is_busy());

        // Повторный запуск не должен подменить Cancelling новым worker'ом.
        state.start(&format!("https://youtu.be/{ID}"));
        assert!(matches!(state.status, Status::Cancelling { .. }));
    }

    #[test]
    fn cancelling_stays_busy_until_worker_reports() {
        let (status, sender, _cancel) = loading();
        let mut state = state(status);
        state.cancel();

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);
        assert!(
            matches!(state.status, Status::Cancelling { .. }),
            "без ответа worker'а запуск должен оставаться заблокированным"
        );

        sender.send(Err(YoutubeError::Cancelled)).unwrap();
        let _ = state.poll(&ctx);
        assert!(matches!(state.status, Status::Idle));
        assert!(!state.is_busy());
    }

    #[test]
    fn loading_result_becomes_ready_with_validated_video() {
        let (status, sender, _cancel) = loading();
        let mut state = state(status);

        sender.send(Ok(metadata())).unwrap();
        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);

        match state.status {
            Status::Ready {
                metadata,
                video,
                cover,
            } => {
                assert_eq!(metadata.id, ID);
                assert_eq!(video.id, ID);
                assert_eq!(
                    video.url,
                    "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
                );
                assert!(cover.is_none());
            }
            _ => panic!("expected Ready"),
        }
    }

    #[test]
    fn disconnected_worker_does_not_leave_loading_forever() {
        let (status, sender, _cancel) = loading();
        let mut state = state(status);
        drop(sender);

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);

        assert!(matches!(state.status, Status::Failed(_)));
    }

    #[test]
    fn download_blocks_second_worker() {
        let (download, sender, _cancel) = downloading();
        let mut state = state_with_download(download);

        assert!(state.is_busy());
        // Второй worker не должен заменить первый: старый канал остаётся
        // живым, поэтому отправка события проходит.
        state.start_download(request());
        assert!(
            sender
                .send(DownloadEvent::Progress(DownloadProgress {
                    downloaded: Some(5),
                    total: Some(10),
                    speed: None,
                    eta: None,
                }))
                .is_ok()
        );

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);
        match &state.download {
            DownloadStatus::Downloading { progress, .. } => {
                assert_eq!(
                    progress.and_then(|progress| progress.downloaded),
                    Some(5)
                );
            }
            _ => panic!("expected the original Downloading worker"),
        }
    }

    #[test]
    fn download_blocks_metadata_fetch() {
        let (download, _sender, _cancel) = downloading();
        let mut state = ready_state();
        state.download = download;

        state.start(&format!("https://youtu.be/{ID}"));
        assert!(
            matches!(state.status, Status::Ready { .. }),
            "пока идёт скачивание, второй yt-dlp не запускается"
        );
    }

    #[test]
    fn download_progress_is_applied() {
        let (download, sender, _cancel) = downloading();
        let mut state = state_with_download(download);

        sender
            .send(DownloadEvent::Progress(DownloadProgress {
                downloaded: Some(50),
                total: Some(100),
                speed: Some(1024.0),
                eta: Some(3),
            }))
            .unwrap();

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);

        match &state.download {
            DownloadStatus::Downloading { progress, .. } => {
                let progress = progress.unwrap();
                assert_eq!(progress.downloaded, Some(50));
                assert_eq!(progress.fraction(), Some(0.5));
            }
            _ => panic!("expected Downloading"),
        }
    }

    #[test]
    fn finished_download_returns_path_for_playlist_integration() {
        let (download, sender, _cancel) = downloading();
        let mut state = state_with_download(download);
        let path = PathBuf::from(r"C:\Music\EndlessDream\Downloads\Track [id].m4a");

        sender
            .send(DownloadEvent::Finished(Ok(path.clone())))
            .unwrap();
        let ctx = egui::Context::default();
        let finished = state.poll(&ctx).unwrap();

        assert_eq!(finished.path, path);
        assert_eq!(finished.title, "Test video");
        assert_eq!(finished.artist, "Artist");
        assert_eq!(finished.duration, Some(Duration::from_secs(212)));
        assert!(matches!(
            state.download,
            DownloadStatus::Completed {
                integration: DownloadIntegration::KeptInDownloads,
                ..
            }
        ));

        state.complete_download(DownloadIntegration::Added);
        assert!(matches!(
            state.download,
            DownloadStatus::Completed {
                integration: DownloadIntegration::Added,
                ..
            }
        ));
    }

    #[test]
    fn failed_download_becomes_failed_and_allows_retry() {
        let (download, sender, _cancel) = downloading();
        let mut state = state_with_download(download);

        sender
            .send(DownloadEvent::Finished(Err(
                YoutubeError::FormatUnavailable,
            )))
            .unwrap();
        let ctx = egui::Context::default();
        assert!(state.poll(&ctx).is_none());
        assert!(matches!(state.download, DownloadStatus::Failed(_)));
        assert!(!state.is_busy());
    }

    #[test]
    fn cancelled_download_returns_to_idle() {
        let (download, sender, _cancel) = downloading();
        let mut state = state_with_download(download);

        sender
            .send(DownloadEvent::Finished(Err(YoutubeError::Cancelled)))
            .unwrap();
        let ctx = egui::Context::default();
        assert!(state.poll(&ctx).is_none());
        assert!(matches!(state.download, DownloadStatus::Idle));
        assert!(!state.is_busy());
    }

    #[test]
    fn cancel_download_moves_to_cancelling_and_blocks_new_download() {
        let (download, _sender, cancel) = downloading();
        let mut state = state_with_download(download);

        state.cancel_download();
        assert!(matches!(state.download, DownloadStatus::Cancelling { .. }));
        assert!(cancel.load(Ordering::Relaxed));
        assert!(state.is_busy());

        state.start_download(request());
        assert!(matches!(state.download, DownloadStatus::Cancelling { .. }));
    }

    #[test]
    fn cancelling_download_stays_busy_until_worker_reports() {
        let (download, sender, _cancel) = downloading();
        let mut state = state_with_download(download);
        state.cancel_download();

        let ctx = egui::Context::default();
        assert!(state.poll(&ctx).is_none());
        assert!(matches!(state.download, DownloadStatus::Cancelling { .. }));

        sender
            .send(DownloadEvent::Finished(Err(YoutubeError::Cancelled)))
            .unwrap();
        let _ = state.poll(&ctx);
        assert!(matches!(state.download, DownloadStatus::Idle));
        assert!(!state.is_busy());
    }

    #[test]
    fn closing_window_cancels_download() {
        let (download, _sender, cancel) = downloading();
        let mut state = state_with_download(download);
        state.show = false;

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);

        assert!(matches!(state.download, DownloadStatus::Cancelling { .. }));
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn not_installed_error_returns_to_tool_panel() {
        let (status, sender, _cancel) = loading();
        let mut state = state(status);

        sender
            .send(Err(YoutubeError::NotInstalled))
            .unwrap();
        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);

        assert!(matches!(state.tool, ToolState::Missing { .. }));
        assert!(matches!(state.status, Status::Idle));
    }

    #[test]
    fn failed_manual_selection_keeps_previous_saved_path() {
        let mut state = YoutubeState::new(Some(PathBuf::from(r"C:\old\yt-dlp.exe")));
        state.show = true;
        let (sender, receiver) = mpsc::channel();
        state.tool = ToolState::CheckingSelected {
            path: PathBuf::from(r"C:\new\yt-dlp.exe"),
            receiver,
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        sender
            .send(Err(youtube::YtDlpError {
                details: "exit code 1".to_string(),
            }))
            .unwrap();

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);

        assert_eq!(
            state.saved_path.as_deref(),
            Some(std::path::Path::new(r"C:\old\yt-dlp.exe"))
        );
        assert!(matches!(state.tool, ToolState::Missing { error: Some(_) }));
        assert!(!state.take_save_request());
    }

    #[test]
    fn successful_manual_selection_updates_path_and_requests_save() {
        let mut state = YoutubeState::new(Some(PathBuf::from(r"C:\old\yt-dlp.exe")));
        state.show = true;
        let selected = PathBuf::from(r"C:\new\yt-dlp.exe");
        let (sender, receiver) = mpsc::channel();
        state.tool = ToolState::CheckingSelected {
            path: selected.clone(),
            receiver,
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        sender.send(Ok(())).unwrap();

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);

        assert_eq!(state.saved_path.as_deref(), Some(selected.as_path()));
        assert!(matches!(
            state.tool,
            ToolState::Ready {
                stale_saved: None,
                ..
            }
        ));
        assert!(state.take_save_request());
        assert!(!state.take_save_request());
    }

    #[test]
    fn closing_window_during_tool_check_cancels_it_and_discards_result() {
        let mut state = YoutubeState::new(Some(PathBuf::from(r"C:\old\yt-dlp.exe")));
        state.show = true;
        state.tool_generation = 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        state.tool = ToolState::CheckingSelected {
            path: PathBuf::from(r"C:\new\yt-dlp.exe"),
            receiver,
            started: Instant::now(),
            cancel: Arc::clone(&cancel),
        };

        state.close();

        assert!(!state.show);
        assert!(cancel.load(Ordering::SeqCst));
        assert!(matches!(state.tool, ToolState::Unknown));
        assert_ne!(state.tool_generation, 1);
        assert_eq!(
            state.saved_path.as_deref(),
            Some(Path::new(r"C:\old\yt-dlp.exe"))
        );

        // Результат, пришедший после закрытия, не должен сохранять путь.
        let _ = sender.send(Ok(()));
        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);
        assert!(matches!(state.tool, ToolState::Unknown));
        assert_eq!(
            state.saved_path.as_deref(),
            Some(Path::new(r"C:\old\yt-dlp.exe"))
        );
        assert!(!state.take_save_request());

        // Повторное открытие снова запускает обнаружение.
        state.open();
        assert!(state.show);
        assert!(matches!(state.tool, ToolState::Checking { .. }));
        state.close();
    }

    #[test]
    fn stale_not_installed_does_not_reset_newly_validated_tool() {
        let (status, sender, _cancel) = loading_with_generation(1);
        let mut state = state(status);
        state.tool_generation = 2;

        let selected = PathBuf::from(r"C:\new\yt-dlp.exe");
        let (selected_sender, selected_receiver) = mpsc::channel();
        state.tool = ToolState::CheckingSelected {
            path: selected.clone(),
            receiver: selected_receiver,
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        selected_sender.send(Ok(())).unwrap();

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);
        assert_eq!(state.saved_path.as_deref(), Some(selected.as_path()));
        assert!(matches!(state.tool, ToolState::Ready { .. }));
        assert!(state.take_save_request());

        // Запоздавший NotInstalled от старого запроса (поколение 1)
        // не должен сбрасывать новый путь и состояние Ready (поколение 2).
        sender
            .send(Err(YoutubeError::NotInstalled))
            .unwrap();
        let _ = state.poll(&ctx);

        assert!(matches!(
            &state.tool,
            ToolState::Ready { path, .. } if path == &selected
        ));
        assert_eq!(state.saved_path.as_deref(), Some(selected.as_path()));
        assert!(matches!(state.status, Status::Idle));
        assert_eq!(state.tool_generation, 2);
        assert!(!state.take_save_request());
    }

    #[test]
    fn progress_bar_with_nonzero_progress_renders_finite_geometry_without_panic() {
        let (mut download, _sender, _cancel) = downloading();
        if let DownloadStatus::Downloading { progress, .. } = &mut download {
            *progress = Some(DownloadProgress {
                downloaded: Some(50),
                total: Some(100),
                speed: Some(1024.0),
                eta: Some(5),
            });
        } else {
            panic!("expected Downloading");
        }

        let ctx = egui::Context::default();
        let screen =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let window_id = egui::Id::new("test_youtube_progress_window");
        let pointer_points = [
            egui::pos2(400.0, 300.0),
            egui::pos2(220.0, 340.0),
            egui::pos2(260.0, 360.0),
            egui::pos2(300.0, 380.0),
            egui::pos2(340.0, 400.0),
            egui::pos2(400.0, 360.0),
        ];

        for point in pointer_points {
            let mut input = egui::RawInput::default();
            input.screen_rect = Some(screen);
            input.events.push(egui::Event::PointerMoved(point));
            let _output = ctx.run(input, |ctx| {
                egui::Window::new("YouTube progress test")
                    .id(window_id)
                    .collapsible(false)
                    .resizable(false)
                    .order(egui::Order::Foreground)
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .default_width(420.0)
                    .show(ctx, |ui| {
                        render_download_status(ui, &download, 1.0);
                    });
            });

            let rect = ctx
                .memory(|memory| memory.area_rect(window_id))
                .expect("YouTube window rect should exist");
            assert!(
                rect.min.x.is_finite()
                    && rect.min.y.is_finite()
                    && rect.max.x.is_finite()
                    && rect.max.y.is_finite(),
                "YouTube window geometry must stay finite: {rect:?}"
            );
            assert!(rect.width().is_finite() && rect.width() > 0.0);
            assert!(rect.height().is_finite() && rect.height() > 0.0);
        }
    }

    #[test]
    fn added_and_already_present_reset_youtube_form_and_hide_backdrop() {
        for integration in [
            DownloadIntegration::Added,
            DownloadIntegration::AlreadyPresent,
        ] {
            assert!(should_reset_youtube_after(integration));
            let mut state = ready_state();
            state.url_input = format!("https://youtu.be/{ID}");
            state.saved_path = Some(PathBuf::from(r"C:\tools\yt-dlp.exe"));
            state.download = DownloadStatus::Completed {
                path: PathBuf::from("track.m4a"),
                integration: DownloadIntegration::KeptInDownloads,
            };
            state.complete_download(integration);

            assert!(state.reset_after_success());

            assert!(state.show, "окно YouTube должно оставаться открытым");
            assert!(state.url_input.is_empty());
            assert!(matches!(&state.status, Status::Idle));
            assert!(matches!(&state.download, DownloadStatus::Idle));
            assert!(!state.show_backdrop);
            assert!(!state.is_busy(), "форма готова к следующей ссылке");
            assert_eq!(
                state.saved_path.as_deref(),
                Some(Path::new(r"C:\tools\yt-dlp.exe"))
            );
            assert!(matches!(&state.tool, ToolState::Ready { .. }));
        }
    }

    #[test]
    fn kept_in_downloads_keeps_message_and_does_not_reset_form() {
        assert!(!should_reset_youtube_after(
            DownloadIntegration::KeptInDownloads
        ));
        let mut kept = ready_state();
        kept.url_input = format!("https://youtu.be/{ID}");
        kept.download = DownloadStatus::Completed {
            path: PathBuf::from("track.m4a"),
            integration: DownloadIntegration::KeptInDownloads,
        };
        kept.complete_download(DownloadIntegration::KeptInDownloads);

        if should_reset_youtube_after(DownloadIntegration::KeptInDownloads) {
            let _ = kept.reset_after_success();
        }

        assert!(kept.show);
        assert!(kept.show_backdrop);
        assert_eq!(kept.url_input, format!("https://youtu.be/{ID}"));
        assert!(matches!(&kept.status, Status::Ready { .. }));
        assert!(matches!(
            &kept.download,
            DownloadStatus::Completed {
                integration: DownloadIntegration::KeptInDownloads,
                ..
            }
        ));
    }

    #[test]
    fn reset_after_success_is_blocked_while_background_operation_runs() {
        let (download, _sender, _cancel) = downloading();
        let mut downloading_state = state_with_download(download);
        downloading_state.url_input = "https://youtu.be/test".to_string();
        downloading_state.show_backdrop = true;

        assert!(!downloading_state.reset_after_success());
        assert_eq!(downloading_state.url_input, "https://youtu.be/test");
        assert!(matches!(
            &downloading_state.download,
            DownloadStatus::Downloading { .. }
        ));
        assert!(downloading_state.show_backdrop);

        let (status, _sender, _cancel) = loading();
        let mut loading_state = state(status);
        loading_state.url_input = "https://youtu.be/test".to_string();
        loading_state.show_backdrop = true;

        assert!(!loading_state.reset_after_success());
        assert_eq!(loading_state.url_input, "https://youtu.be/test");
        assert!(matches!(&loading_state.status, Status::Loading { .. }));
        assert!(loading_state.show_backdrop);
    }

    #[test]
    fn metadata_cover_is_uploaded_to_texture_from_memory() {
        let (status, sender, _cancel) = loading();
        let mut state = state(status);
        let mut video_metadata = metadata();
        video_metadata.cover = Some(CoverImage {
            width: 2,
            height: 2,
            rgba: [255, 0, 0, 255].repeat(4),
            bytes: vec![0xFF, 0xD8, 0xFF],
        });
        sender.send(Ok(video_metadata)).unwrap();

        let ctx = egui::Context::default();
        let _ = state.poll(&ctx);

        match &state.status {
            Status::Ready {
                metadata,
                cover: Some(texture),
                ..
            } => {
                assert!(metadata.cover.is_some());
                assert!(texture.size_vec2().x > 0.0 && texture.size_vec2().y > 0.0);
            }
            _ => panic!("expected Ready with cover texture"),
        }
    }

    #[test]
    fn preview_size_preserves_aspect_and_fits_available_area() {
        let natural = fit_preview_size(egui::vec2(320.0, 180.0), 360.0, 270.0);
        assert_eq!(natural, egui::vec2(320.0, 180.0));

        let by_width = fit_preview_size(egui::vec2(1280.0, 720.0), 360.0, 270.0);
        assert!((by_width.x - 360.0).abs() < 0.01);
        assert!((by_width.y - 202.5).abs() < 0.01);

        let by_height = fit_preview_size(egui::vec2(1280.0, 720.0), 800.0, 180.0);
        assert!((by_height.x - 320.0).abs() < 0.01);
        assert_eq!(by_height.y, 180.0);

        for (natural_w, natural_h, max_w, max_h) in [
            (0.0, 0.0, 0.0, 0.0),
            (f32::NAN, 180.0, 360.0, f32::INFINITY),
            (-100.0, -50.0, -10.0, -20.0),
            (320.0, 180.0, f32::INFINITY, f32::NAN),
        ] {
            let size = fit_preview_size(
                egui::vec2(natural_w, natural_h),
                max_w,
                max_h,
            );
            assert!(
                size.x.is_finite()
                    && size.y.is_finite()
                    && size.x > 0.0
                    && size.y > 0.0,
                "preview size must be finite and positive: {size:?}"
            );
        }
    }

    #[test]
    fn youtube_window_size_fits_available_area() {
        let (default_width, max_width, max_height) =
            youtube_window_size(1280.0, 720.0, 1.0);
        assert_eq!(max_width, 1256.0);
        assert_eq!(max_height, 696.0);
        assert_eq!(default_width, 420.0);

        let (default_width, max_width, max_height) =
            youtube_window_size(400.0, 300.0, 2.0);
        assert!(default_width <= max_width);
        assert!(max_width <= 400.0);
        assert!(max_height <= 300.0);

        for (width, height, scale) in [
            (f32::NAN, 300.0, 1.0),
            (400.0, f32::INFINITY, 2.0),
            (-1.0, -1.0, f32::INFINITY),
        ] {
            let (default_width, max_width, max_height) =
                youtube_window_size(width, height, scale);
            for value in [default_width, max_width, max_height] {
                assert!(value.is_finite() && value > 0.0);
            }
            assert!(default_width <= max_width);
        }

        for (height, scale) in [(240.0, 1.0), (80.0, 2.0), (f32::NAN, 1.0)] {
            let preview = preview_height_limit(height, scale);
            assert!(preview.is_finite() && preview > 0.0);
            if height.is_finite() {
                assert!(preview <= height);
            }
        }
    }

    #[test]
    fn manual_close_releases_ready_preview_and_allows_new_request() {
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "test_youtube_close_cover",
            egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255, 0, 0, 255]),
            egui::TextureOptions::LINEAR,
        );
        let mut state = state(Status::Ready {
            metadata: metadata(),
            video: video(),
            cover: Some(texture),
        });
        state.url_input = format!("https://youtu.be/{ID}");
        state.saved_path = Some(PathBuf::from(r"C:\tools\yt-dlp.exe"));
        state.show = true;

        state.close();

        assert!(!state.show);
        assert!(matches!(&state.status, Status::Idle));
        assert!(matches!(&state.tool, ToolState::Ready { .. }));
        assert_eq!(
            state.saved_path.as_deref(),
            Some(Path::new(r"C:\tools\yt-dlp.exe"))
        );
        assert!(!state.is_busy());

        state.open();
        assert!(state.show);
        assert!(matches!(&state.status, Status::Idle));
        assert_eq!(state.url_input, format!("https://youtu.be/{ID}"));
    }

    #[test]
    fn manual_close_does_not_break_active_metadata_operation() {
        let (status, _sender, cancel) = loading();
        let mut state = state(status);
        state.close();

        assert!(!state.show);
        assert!(matches!(&state.status, Status::Cancelling { .. }));
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn reset_after_success_ignores_late_events_from_previous_download() {
        let path = PathBuf::from("track.m4a");
        let (download, sender, _cancel) = downloading();
        let mut state = state_with_download(download);
        state.url_input = format!("https://youtu.be/{ID}");
        state.show = true;

        sender.send(DownloadEvent::Finished(Ok(path))).unwrap();
        let ctx = egui::Context::default();
        let finished = state.poll(&ctx).unwrap();
        assert_eq!(finished.path, PathBuf::from("track.m4a"));
        state.complete_download(DownloadIntegration::Added);
        assert!(state.reset_after_success());

        // Старый канал уже закрыт/отброшен и не может вернуть превью или статус.
        assert!(
            sender
                .send(DownloadEvent::Progress(DownloadProgress {
                    downloaded: Some(10),
                    total: Some(100),
                    speed: None,
                    eta: None,
                }))
                .is_err()
        );
        let _ = state.poll(&ctx);
        assert!(state.url_input.is_empty());
        assert!(matches!(&state.status, Status::Idle));
        assert!(matches!(&state.download, DownloadStatus::Idle));
        assert!(state.show);
        assert!(!state.show_backdrop);
    }
}
