//! Получение метаданных YouTube и скачивание одного аудио через `yt-dlp`.
//!
//! Модуль только разбирает ссылку, запускает `yt-dlp`, загружает обложку в
//! временный каталог и сохраняет M4A/AAC в `Downloads` музыкальной
//! библиотеки. Вся работа выполняется в фоновом потоке, который создаёт UI;
//! здесь нет обращений к egui и изменений плейлистов.

use crate::i18n::tr;
use serde::Deserialize;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Общий дедлайн на метаданные и обложку. YouTube иногда отвечает долго, но
/// зависание не должно оставлять окно в вечном spinner'е. Оставшееся время
/// передаётся каждому процессу, поэтому несколько запусков не суммируются.
const TOTAL_FETCH_TIMEOUT: Duration = Duration::from_secs(75);

/// Общий дедлайн скачивания одного аудиофайла. Отдельный от метаданных:
/// загрузка может быть длинной, но не бесконечной.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Формат, который гарантированно поддерживается текущим аудиодвижком.
/// Только M4A/AAC, без Opus/WebM и без последующей конвертации.
const DOWNLOAD_FORMAT: &str = "bestaudio[ext=m4a][acodec^=mp4a]";

/// Префикс машинно-читаемой строки прогресса yt-dlp.
const PROGRESS_MARKER: &str = "EDPROGRESS;";

/// Сколько ждать завершения процесса после kill, прежде чем закрыть Job
/// Object и убить всё дерево. Ожидание ограничено, чтобы UI не завис.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Сколько ждать читателей stdout/stderr после выхода процесса. Наследованные
/// дочерними процессами пайпы могут не закрыться сразу; ждать вечно нельзя.
const READER_GRACE: Duration = Duration::from_secs(2);

/// Ограничение на stdout/stderr, чтобы сбойный процесс не съел память.
const MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Ограничение на файл обложки. `hqdefault.jpg` весит десятки килобайт,
/// но проверка защищает от неожиданно большого ответа.
const MAX_COVER_BYTES: u64 = 10 * 1024 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Проверенная ссылка на одно видео. Наружу отдаём только канонический URL,
/// собранный из video id, а не исходную строку пользователя.
#[derive(Clone, Debug)]
pub(crate) struct VideoUrl {
    pub(crate) id: String,
    pub(crate) url: String,
}

impl VideoUrl {
    pub(crate) fn as_str(&self) -> &str {
        &self.url
    }
}

/// Метаданные, которые показывает окно. Обложка уже декодирована в RGBA,
/// поэтому UI-потоку не нужно заниматься JPEG/PNG.
#[derive(Clone, Debug)]
pub(crate) struct Metadata {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) artist: Option<String>,
    pub(crate) duration: Option<Duration>,
    pub(crate) cover: Option<CoverImage>,
}

#[derive(Clone, Debug)]
pub(crate) struct CoverImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
    /// Исходные JPEG/PNG-байты для встраивания в теги скачанного файла.
    pub(crate) bytes: Vec<u8>,
}

/// Машинно-читаемый прогресс из `--progress-template` yt-dlp.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct DownloadProgress {
    pub(crate) downloaded: Option<u64>,
    pub(crate) total: Option<u64>,
    pub(crate) speed: Option<f64>,
    pub(crate) eta: Option<u64>,
}

impl DownloadProgress {
    pub(crate) fn fraction(&self) -> Option<f32> {
        let total = self.total.filter(|total| *total > 0)?;
        let downloaded = self.downloaded?;
        Some((downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }
}

/// События фонового скачивания. Прогресс и финальный результат идут по
/// одному каналу; файл уже полностью сохранён до `Finished`.
pub(crate) enum DownloadEvent {
    Progress(DownloadProgress),
    Finished(Result<PathBuf, YoutubeError>),
}

/// Ошибки этапа 1. UI переводит их в понятные сообщения, а сырые детали
/// yt-dlp показываются отдельной строкой.
#[derive(Clone, Debug)]
pub(crate) enum YoutubeError {
    NotInstalled,
    Cancelled,
    Timeout,
    InvalidUrl,
    PlaylistNotSupported,
    LiveNotSupported,
    DrmNotSupported,
    BotCheck(String),
    JsRuntimeRequired(String),
    Unavailable(String),
    ProcessFailed(String),
    InvalidJson(String),
    FormatUnavailable,
}

impl YoutubeError {
    pub(crate) fn title(&self) -> &'static str {
        match self {
            Self::NotInstalled => tr(
                "yt-dlp was not found",
                "yt-dlp не найден",
            ),
            Self::Cancelled => tr("Cancelled", "Отменено"),
            Self::Timeout => tr("YouTube did not respond", "YouTube не ответил"),
            Self::InvalidUrl => tr(
                "Enter a link to one YouTube video",
                "Вставьте ссылку на одно видео YouTube",
            ),
            Self::PlaylistNotSupported => tr(
                "Only single videos are supported",
                "Поддерживаются только отдельные видео",
            ),
            Self::LiveNotSupported => tr(
                "Live streams are not supported",
                "Прямые трансляции не поддерживаются",
            ),
            Self::DrmNotSupported => tr(
                "This video is protected",
                "Это видео защищено",
            ),
            Self::BotCheck(_) => tr(
                "YouTube requested verification",
                "YouTube запросил проверку",
            ),
            Self::JsRuntimeRequired(_) => tr(
                "A JavaScript runtime is required",
                "Требуется JavaScript runtime",
            ),
            Self::Unavailable(_) => tr("Video unavailable", "Видео недоступно"),
            Self::ProcessFailed(_) => tr(
                "Could not get video information",
                "Не удалось получить информацию о видео",
            ),
            Self::InvalidJson(_) => tr(
                "Could not read video metadata",
                "Не удалось прочитать метаданные видео",
            ),
            Self::FormatUnavailable => tr(
                "No compatible M4A audio",
                "Нет совместимого аудио M4A",
            ),
        }
    }

    pub(crate) fn details(&self) -> Option<&str> {
        match self {
            Self::BotCheck(details)
            | Self::JsRuntimeRequired(details)
            | Self::Unavailable(details)
            | Self::ProcessFailed(details)
            | Self::InvalidJson(details) => Some(details),
            _ => None,
        }
    }

    pub(crate) fn hint(&self) -> Option<&'static str> {
        match self {
            Self::NotInstalled => Some(tr(
                "Install yt-dlp.exe and add it to PATH, or put it next to Endless Dream.exe.",
                "Установите yt-dlp.exe и добавьте его в PATH или положите рядом с Endless Dream.exe.",
            )),
            Self::Timeout => Some(tr(
                "Check your internet connection and try again.",
                "Проверьте подключение к интернету и повторите попытку.",
            )),
            Self::PlaylistNotSupported => Some(tr(
                "Paste a link to a single video: youtube.com/watch?v=... or youtu.be/...",
                "Вставьте ссылку на одно видео: youtube.com/watch?v=... или youtu.be/...",
            )),
            Self::BotCheck(_) => Some(tr(
                "Update yt-dlp and install Deno (recommended) or Node.js. Automatic bypass is not supported.",
                "Обновите yt-dlp и установите Deno (рекомендуется) или Node.js. Автоматический обход не поддерживается.",
            )),
            Self::JsRuntimeRequired(_) => Some(tr(
                "Install Deno (recommended) or Node.js, then try again.",
                "Установите Deno (рекомендуется) или Node.js и повторите попытку.",
            )),
            Self::FormatUnavailable => Some(tr(
                "This video has no M4A/AAC audio track that the player can use.",
                "У этого видео нет аудиодорожки M4A/AAC, которую поддерживает плеер.",
            )),
            _ => None,
        }
    }
}

/// Проверяет и нормализует ссылку. Принимаются только отдельные видео;
/// плейлисты, каналы, поиск и посторонние сайты отклоняются.
pub(crate) fn parse_video_url(input: &str) -> Result<VideoUrl, YoutubeError> {
    let input = input.trim();
    if input.is_empty()
        || input
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(YoutubeError::InvalidUrl);
    }

    let (scheme, rest) = input.split_once("://").ok_or(YoutubeError::InvalidUrl)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(YoutubeError::InvalidUrl);
    }

    let authority_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return Err(YoutubeError::InvalidUrl);
    }

    let host = authority.to_ascii_lowercase();
    let after_authority = &rest[authority_end..];
    let (path_and_query, _fragment) = after_authority
        .split_once('#')
        .map_or((after_authority, ""), |(left, right)| (left, right));
    let (path, query) = path_and_query
        .split_once('?')
        .map_or((path_and_query, ""), |(left, right)| (left, right));

    match host.as_str() {
        "youtu.be" => {
            let id = single_path_segment(path).ok_or(YoutubeError::InvalidUrl)?;
            make_video(id)
        }
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
            parse_youtube_path(path, query)
        }
        _ => Err(YoutubeError::InvalidUrl),
    }
}

fn parse_youtube_path(path: &str, query: &str) -> Result<VideoUrl, YoutubeError> {
    let segments: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();

    match segments.as_slice() {
        ["watch"] => {
            let id = query_value(query, "v").ok_or(YoutubeError::InvalidUrl)?;
            make_video(id)
        }
        ["shorts", id] | ["embed", id] | ["v", id] => make_video(id),
        ["live", _] => Err(YoutubeError::LiveNotSupported),
        ["playlist", ..] | ["channel", ..] | ["c", ..] | ["user", ..] | ["results", ..]
        | ["feed", ..] | ["hashtag", ..] => Err(YoutubeError::PlaylistNotSupported),
        _ => Err(YoutubeError::PlaylistNotSupported),
    }
}

fn single_path_segment(path: &str) -> Option<&str> {
    let mut segments = path
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty());
    let first = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    Some(first)
}

fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then_some(value)
    })
}

fn make_video(id: &str) -> Result<VideoUrl, YoutubeError> {
    if !is_valid_video_id(id) {
        return Err(YoutubeError::InvalidUrl);
    }
    Ok(VideoUrl {
        id: id.to_string(),
        url: format!("https://www.youtube.com/watch?v={id}"),
    })
}

fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Запускает получение метаданных. Вызывается из UI-потока в отдельном
/// `thread::spawn`; `cancel` позволяет прервать и yt-dlp, и загрузку обложки.
pub(crate) fn fetch_metadata(
    video: &VideoUrl,
    cancel: &AtomicBool,
) -> Result<Metadata, YoutubeError> {
    // Обложка и метаданные делят один дедлайн: каждый следующий процесс
    // получает только оставшееся время, а не полный таймаут заново.
    let deadline = Instant::now() + TOTAL_FETCH_TIMEOUT;

    let args = metadata_args(video.as_str());
    let timeout = remaining_timeout(deadline)?;
    let output = run_process(&ytdlp_program(), &args, cancel, timeout, None)?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(classify_failure(&stderr, output.code));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let json = extract_json_object(&text)
        .ok_or_else(|| YoutubeError::InvalidJson("yt-dlp returned no JSON object".to_string()))?;
    let raw: RawMetadata =
        serde_json::from_str(json).map_err(|err| YoutubeError::InvalidJson(err.to_string()))?;

    let mut metadata = raw.into_metadata(&video.id)?;
    metadata.cover = download_cover(video, cancel, deadline)?;
    Ok(metadata)
}

/// Оставшееся до общего дедлайна время. Нулевой остаток означает таймаут:
/// новый процесс уже не запускаем.
fn remaining_timeout(deadline: Instant) -> Result<Duration, YoutubeError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(YoutubeError::Timeout)
    } else {
        Ok(remaining)
    }
}

fn metadata_args(url: &str) -> Vec<OsString> {
    vec![
        OsString::from("--dump-single-json"),
        OsString::from("--skip-download"),
        OsString::from("--no-playlist"),
        OsString::from("--ignore-config"),
        OsString::from("--no-warnings"),
        OsString::from("--color"),
        OsString::from("never"),
        OsString::from("--encoding"),
        OsString::from("utf-8"),
        OsString::from("--"),
        OsString::from(url),
    ]
}

/// Стабильный JPEG-адрес обложки 16:9. Строится только из уже проверенного
/// 11-символьного video id, а не из thumbnail URL, который вернул yt-dlp:
/// так в загрузку не попадают произвольные адреса из внешних метаданных.
/// `mqdefault.jpg` (320x180) не содержит вшитых чёрных полос, в отличие от
/// `hqdefault.jpg` (480x360, 4:3 с letterbox).
fn cover_url(video_id: &str) -> Option<String> {
    is_valid_video_id(video_id)
        .then(|| format!("https://i.ytimg.com/vi/{video_id}/mqdefault.jpg"))
}

/// Скачивает одну обложку `hqdefault.jpg` через generic extractor yt-dlp
/// напрямую в память (stdout). Это единственная попытка: обложка не
/// критична, а общий дедлайн уже ограничивает ожидание. Отмена проверяется
/// внутри `run_process` до spawn.
fn download_cover(
    video: &VideoUrl,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<Option<CoverImage>, YoutubeError> {
    let Some(url) = cover_url(&video.id) else {
        return Ok(None);
    };
    // Если метаданные уже съели весь дедлайн, обложку не запрашиваем.
    let Ok(timeout) = remaining_timeout(deadline) else {
        return Ok(None);
    };

    let args = vec![
        OsString::from("--ignore-config"),
        OsString::from("--no-warnings"),
        OsString::from("--no-playlist"),
        OsString::from("--quiet"),
        OsString::from("--no-progress"),
        OsString::from("--force-overwrites"),
        OsString::from("-o"),
        OsString::from("-"),
        OsString::from("--"),
        OsString::from(url),
    ];

    match run_process(&ytdlp_program(), &args, cancel, timeout, None) {
        Ok(output) if output.success => Ok(decode_cover_bytes(output.stdout)),
        Ok(_) => Ok(None),
        Err(YoutubeError::Cancelled) => Err(YoutubeError::Cancelled),
        Err(_) => Ok(None),
    }
}

fn decode_cover_bytes(bytes: Vec<u8>) -> Option<CoverImage> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_COVER_BYTES {
        return None;
    }

    let image = image::load_from_memory(&bytes).ok()?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some(CoverImage {
        width,
        height,
        rgba: rgba.into_raw(),
        bytes,
    })
}

/// Скачивает аудио одного видео в `Downloads` музыкальной библиотеки.
///
/// Аудио сначала попадает в системный temp (вне библиотеки), затем
/// копируется в `*.part` рядом с финальным именем, теги пишутся только в
/// эту копию, и только после проверки выполняется атомарное переименование.
pub(crate) fn download_audio(
    video: &VideoUrl,
    title: &str,
    artist: &str,
    cover: Option<Vec<u8>>,
    cancel: &AtomicBool,
    events: &mpsc::Sender<DownloadEvent>,
) -> Result<PathBuf, YoutubeError> {
    // Исполнитель необязателен: в теги всегда попадает понятное значение.
    let artist = if artist.trim().is_empty() {
        "Unknown Artist"
    } else {
        artist.trim()
    };

    let temp = TempDir::new(&video.id)?;
    let output_template = temp.path().join("audio.%(ext)s");
    let args = download_args(video.as_str(), &output_template);

    let output = run_process(
        &ytdlp_program(),
        &args,
        cancel,
        DOWNLOAD_TIMEOUT,
        Some(events),
    )?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(classify_failure(&stderr, output.code));
    }

    let source = find_downloaded_audio(temp.path()).ok_or(YoutubeError::FormatUnavailable)?;
    finalize_download(
        &source,
        &video.id,
        title,
        artist,
        cover.as_deref(),
        cancel,
    )
}

fn download_args(url: &str, output_template: &Path) -> Vec<OsString> {
    vec![
        OsString::from("--ignore-config"),
        OsString::from("--no-warnings"),
        OsString::from("--no-playlist"),
        // Стабильный машинный вывод: без ANSI-цветов и в UTF-8.
        OsString::from("--color"),
        OsString::from("never"),
        OsString::from("--encoding"),
        OsString::from("utf-8"),
        // Машинно-читаемый прогресс: UI не парсит локализованный текст.
        // `--progress` нужен и для пайпа: без него некоторые версии yt-dlp
        // считают, что прогресс-бар показывать некуда.
        OsString::from("--newline"),
        OsString::from("--progress"),
        OsString::from("--progress-template"),
        OsString::from(format!(
            "download:{PROGRESS_MARKER}%(progress.downloaded_bytes)s;\
             %(progress.total_bytes)s;%(progress.total_bytes_estimate)s;\
             %(progress.speed)s;%(progress.eta)s"
        )),
        OsString::from("-f"),
        OsString::from(DOWNLOAD_FORMAT),
        OsString::from("-o"),
        output_template.as_os_str().to_os_string(),
        OsString::from("--"),
        OsString::from(url),
    ]
}

/// Ищет единственный готовый M4A-файл в temp. `.part` и любые другие
/// контейнеры (WebM/Opus/MP4) намеренно не принимаются.
fn find_downloaded_audio(temp: &Path) -> Option<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(temp)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("m4a"))
        })
        .filter(|path| fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0))
        .collect();
    paths.sort();
    paths.into_iter().next()
}

fn finalize_download(
    source: &Path,
    video_id: &str,
    title: &str,
    artist: &str,
    cover: Option<&[u8]>,
    cancel: &AtomicBool,
) -> Result<PathBuf, YoutubeError> {
    let directory = downloads_dir()?;
    finalize_download_in(
        source, &directory, video_id, title, artist, cover, cancel,
    )
}

/// Общая часть сохранения: `directory` передаётся явно, чтобы правила
/// `.part`/уникальности/очистки можно было проверить без реальной папки
/// `Music` пользователя.
fn finalize_download_in(
    source: &Path,
    directory: &Path,
    video_id: &str,
    title: &str,
    artist: &str,
    cover: Option<&[u8]>,
    cancel: &AtomicBool,
) -> Result<PathBuf, YoutubeError> {
    fs::create_dir_all(directory).map_err(|err| {
        YoutubeError::ProcessFailed(format!("could not create Downloads folder: {err}"))
    })?;

    let stem = safe_file_stem(title);
    let base = format!("{stem} [{video_id}]");
    let destination = unique_destination(directory, &base, "m4a")?;
    let part = part_path(&destination);

    copy_to_part(source, &part, cancel)?;

    // Теги пишем только в копию. Если Lofty не смог записать теги/обложку,
    // перекопируем исходный аудиофайл: корректный звук важнее тегов.
    if write_tags(&part, title, artist, cover).is_err() {
        let _ = fs::remove_file(&part);
        if let Err(err) = copy_to_part(source, &part, cancel) {
            let _ = fs::remove_file(&part);
            return Err(err);
        }
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = fs::remove_file(&part);
        return Err(YoutubeError::Cancelled);
    }

    let size = fs::metadata(&part).map(|metadata| metadata.len()).unwrap_or(0);
    if size == 0 {
        let _ = fs::remove_file(&part);
        return Err(YoutubeError::ProcessFailed(
            "downloaded audio file is empty".to_string(),
        ));
    }

    fs::rename(&part, &destination).map_err(|err| {
        let _ = fs::remove_file(&part);
        YoutubeError::ProcessFailed(format!("could not save downloaded audio: {err}"))
    })?;

    Ok(destination)
}

fn downloads_dir() -> Result<PathBuf, YoutubeError> {
    let music = directories::UserDirs::new()
        .and_then(|dirs| dirs.audio_dir().map(Path::to_path_buf))
        .or_else(|| {
            directories::BaseDirs::new().map(|dirs| dirs.home_dir().join("Music"))
        })
        .ok_or_else(|| {
            YoutubeError::ProcessFailed("could not locate the Music folder".to_string())
        })?;
    Ok(music.join("EndlessDream").join("Downloads"))
}

fn part_path(destination: &Path) -> PathBuf {
    let mut name = destination
        .file_name()
        .unwrap_or_default()
        .to_os_string();
    name.push(".part");
    destination.with_file_name(name)
}

fn unique_destination(
    directory: &Path,
    stem: &str,
    extension: &str,
) -> Result<PathBuf, YoutubeError> {
    for index in 0..1000u32 {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!(" ({})", index + 1)
        };
        let candidate = directory.join(format!("{stem}{suffix}.{extension}"));
        if !candidate.exists() && !part_path(&candidate).exists() {
            return Ok(candidate);
        }
    }

    Err(YoutubeError::ProcessFailed(
        "could not choose a unique file name in Downloads".to_string(),
    ))
}

fn copy_to_part(source: &Path, part: &Path, cancel: &AtomicBool) -> Result<(), YoutubeError> {
    let result = copy_to_part_inner(source, part, cancel);
    if result.is_err() {
        let _ = fs::remove_file(part);
    }
    result
}

fn copy_to_part_inner(
    source: &Path,
    part: &Path,
    cancel: &AtomicBool,
) -> Result<(), YoutubeError> {
    let mut input = fs::File::open(source).map_err(|err| {
        YoutubeError::ProcessFailed(format!("could not open downloaded audio: {err}"))
    })?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(part)
        .map_err(|err| {
            YoutubeError::ProcessFailed(format!("could not create .part file: {err}"))
        })?;

    let mut buffer = [0u8; 1024 * 1024];
    let mut total: u64 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(YoutubeError::Cancelled);
        }
        let read = input.read(&mut buffer).map_err(|err| {
            YoutubeError::ProcessFailed(format!("could not read downloaded audio: {err}"))
        })?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read]).map_err(|err| {
            YoutubeError::ProcessFailed(format!("could not write downloaded audio: {err}"))
        })?;
        total += read as u64;
    }
    output.flush().map_err(|err| {
        YoutubeError::ProcessFailed(format!("could not flush downloaded audio: {err}"))
    })?;
    drop(output);

    if total == 0 {
        return Err(YoutubeError::ProcessFailed(
            "downloaded audio file is empty".to_string(),
        ));
    }
    Ok(())
}

fn write_tags(
    path: &Path,
    title: &str,
    artist: &str,
    cover: Option<&[u8]>,
) -> Result<(), String> {
    use lofty::{Accessor, MimeType, Picture, PictureType, Tag, TagExt, TagType};

    let mut tag = Tag::new(TagType::Mp4Ilst);
    tag.set_title(title.to_string());
    tag.set_artist(artist.to_string());

    if let Some(bytes) = cover {
        let mime = if bytes.starts_with(&[0xFF, 0xD8]) {
            Some(MimeType::Jpeg)
        } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(MimeType::Png)
        } else {
            None
        };
        if let Some(mime) = mime {
            tag.push_picture(Picture::new_unchecked(
                PictureType::CoverFront,
                Some(mime),
                None,
                bytes.to_vec(),
            ));
        }
    }

    tag.save_to_path(path).map_err(|err| err.to_string())
}

/// Безопасный стем имени: без разделителей/запрещённых Windows-символов,
/// без хвостовых точек и пробелов, с защитой от reserved-имён и слишком
/// длинных названий.
fn safe_file_stem(title: &str) -> String {
    let mut cleaned = String::new();
    for ch in title.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    while cleaned.contains("  ") {
        cleaned = cleaned.replace("  ", " ");
    }

    let mut stem: String = cleaned.trim().chars().take(80).collect();
    stem = stem.trim_end_matches([' ', '.']).to_string();
    if stem.is_empty() {
        stem = "YouTube".to_string();
    }
    if is_windows_reserved_name(&stem) {
        stem.push('_');
    }
    stem
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }

    for prefix in ["COM", "LPT"] {
        if let Some(number) = upper.strip_prefix(prefix)
            && number.len() == 1
            && matches!(number.as_bytes()[0], b'1'..=b'9')
        {
            return true;
        }
    }
    false
}

fn parse_progress_line(line: &str) -> Option<DownloadProgress> {
    // Маркер ищем в любом месте строки: некоторые версии yt-dlp добавляют
    // к progress-template собственный префикс. Локализованный текст при
    // этом не парсится — только машинные поля после маркера.
    let start = line.find(PROGRESS_MARKER)?;
    let rest = &line[start + PROGRESS_MARKER.len()..];
    let mut fields = rest.split(';');

    let downloaded = parse_u64(fields.next()?)?;
    let total_bytes = parse_u64(fields.next().unwrap_or(""));
    let total_estimate = parse_u64(fields.next().unwrap_or(""));
    let speed = parse_f64(fields.next().unwrap_or(""));
    let eta = parse_u64(fields.next().unwrap_or(""));

    Some(DownloadProgress {
        downloaded: Some(downloaded),
        total: total_bytes.or(total_estimate),
        speed,
        eta,
    })
}

fn parse_u64(value: &str) -> Option<u64> {
    let value = value.trim();
    (!value.is_empty() && value != "NA" && value != "None")
        .then(|| value.parse::<u64>().ok())
        .flatten()
}

fn parse_f64(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() || value == "NA" || value == "None" {
        return None;
    }
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn ytdlp_program() -> OsString {
    // Сначала проверенный и закэшированный путь: он уже учитывает override
    // окружения, приоритеты поиска и ручной выбор пользователя.
    if let Some(path) = cached_ytdlp() {
        return path.into_os_string();
    }

    if let Some(path) = std::env::var_os("ENDLESS_DREAM_YTDLP") {
        if !path.is_empty() {
            return path;
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(ytdlp_file_name());
            if candidate.is_file() {
                return candidate.into_os_string();
            }
        }
    }

    OsString::from(ytdlp_file_name())
}

/// Сколько ждать ответа `yt-dlp --version`. Проверка не должна подвешивать
/// интерфейс даже на медленном диске или антивирусе; 15 секунд оставляют
/// запас для холодного старта однофайловой сборки.
const YTDLP_VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// Имя исполняемого файла на текущей платформе.
fn ytdlp_file_name() -> &'static str {
    if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" }
}

/// Откуда взят найденный `yt-dlp`. Нужен только для приоритета поиска и
/// предупреждения о нерабочем сохранённом пути.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum YtDlpSource {
    /// Явное переопределение через `ENDLESS_DREAM_YTDLP`.
    Override,
    NextToExe,
    Saved,
    Downloads,
    Path,
}

/// Рабочий `yt-dlp`, найденный при проверке.
#[derive(Clone, Debug)]
pub(crate) struct YtDlpTool {
    pub(crate) path: PathBuf,
    /// Сохранённый путь не сработал, но найден запасной вариант.
    pub(crate) stale_saved: Option<PathBuf>,
}

/// Инструмент не найден. `saved_path` позволяет UI объяснить, что именно
/// сохранённый путь больше не существует или не запускается.
#[derive(Clone, Debug)]
pub(crate) struct YtDlpMissing {
    pub(crate) saved_path: Option<PathBuf>,
}

/// Результат поиска `yt-dlp` в фоновом потоке.
#[derive(Clone, Debug)]
pub(crate) enum YtDlpLookup {
    Ready(YtDlpTool),
    Missing(YtDlpMissing),
}

/// Причина, по которой выбранный файл не признан рабочим `yt-dlp`.
#[derive(Clone, Debug)]
pub(crate) struct YtDlpError {
    pub(crate) details: String,
}

/// Путь к `yt-dlp`, успешно прошедший проверку в текущей сессии. Кэш
/// избавляет от повторного запуска `--version` на каждом кадре UI.
fn ytdlp_cache() -> &'static Mutex<Option<PathBuf>> {
    static CACHE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cached_ytdlp() -> Option<PathBuf> {
    ytdlp_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn remember_ytdlp_if_active(path: &Path, cancel: &AtomicBool) -> bool {
    let mut cache = ytdlp_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    *cache = Some(path.to_path_buf());
    true
}

/// Сбрасывает кэш, если файл перестал запускаться уже во время сессии.
pub(crate) fn clear_ytdlp_cache() {
    let mut cache = ytdlp_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache = None;
}

/// Стандартная папка Downloads текущего пользователя.
///
/// На Windows используется Known Folder API: она учитывает перенос папки
/// пользователем и OneDrive-редирект, в отличие от ручной сборки пути.
#[cfg(windows)]
fn system_downloads_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };

    let mut raw: *mut u16 = std::ptr::null_mut();
    // SAFETY: API возвращает строку, выделенную CoTaskMemAlloc; читаем её до
    // первого NUL и освобождаем ровно один раз через CoTaskMemFree.
    unsafe {
        let hr = SHGetKnownFolderPath(
            &FOLDERID_Downloads,
            KF_FLAG_DEFAULT as u32,
            std::ptr::null_mut(),
            &mut raw,
        );
        if hr < 0 || raw.is_null() {
            if !raw.is_null() {
                CoTaskMemFree(raw.cast());
            }
            return None;
        }

        let mut len = 0usize;
        while len < 32_768 && *raw.add(len) != 0 {
            len += 1;
        }
        let path = PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(raw, len)));
        CoTaskMemFree(raw.cast());
        path.is_dir().then_some(path)
    }
}

#[cfg(not(windows))]
fn system_downloads_dir() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("HOME")?).join("Downloads");
    path.is_dir().then_some(path)
}

/// Порядок поиска: переопределение окружением, рядом с exe, сохранённый
/// путь, Downloads, PATH. Возвращаются только реально существующие файлы.
fn candidate_paths(
    override_path: Option<&Path>,
    next_to_exe: Option<&Path>,
    saved: Option<&Path>,
    downloads: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Vec<(YtDlpSource, PathBuf)> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();

    let mut add = |source: YtDlpSource, path: &Path| {
        if !path.is_file() {
            return;
        }
        let key = candidate_key(path);
        if seen.insert(key) {
            candidates.push((source, path.to_path_buf()));
        }
    };

    if let Some(path) = override_path {
        add(YtDlpSource::Override, path);
    }
    if let Some(path) = next_to_exe {
        add(YtDlpSource::NextToExe, path);
    }
    if let Some(path) = saved {
        add(YtDlpSource::Saved, path);
    }
    if let Some(path) = downloads {
        add(YtDlpSource::Downloads, path);
    }
    if let Some(path_var) = path_var {
        let file_name = ytdlp_file_name();
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(file_name);
            add(YtDlpSource::Path, &candidate);
        }
    }

    candidates
}

/// Ключ для дедупликации: на Windows пути сравниваются без учёта регистра.
fn candidate_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text.into_owned()
    }
}

fn runtime_candidates(saved: Option<&Path>) -> Vec<(YtDlpSource, PathBuf)> {
    let override_path = std::env::var_os("ENDLESS_DREAM_YTDLP")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let next_to_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(ytdlp_file_name())));
    let downloads = system_downloads_dir().map(|dir| dir.join(ytdlp_file_name()));
    let path_var = std::env::var_os("PATH");

    candidate_paths(
        override_path.as_deref(),
        next_to_exe.as_deref(),
        saved,
        downloads.as_deref(),
        path_var.as_deref(),
    )
}

/// Ищет и проверяет `yt-dlp` по заданному приоритету. Вызывается из
/// фонового потока, поэтому не блокирует UI. `cancel` позволяет прервать
/// проверку при закрытии окна; отменённый результат не попадает в кэш.
pub(crate) fn lookup_ytdlp(saved: Option<&Path>, cancel: &AtomicBool) -> YtDlpLookup {
    let candidates = runtime_candidates(saved);
    let result = lookup_candidates(&candidates, saved, |path| {
        !cancel.load(Ordering::Relaxed)
            && validate_ytdlp_cancellable(path, cancel).is_ok()
    });
    if !cancel.load(Ordering::Relaxed)
        && let YtDlpLookup::Ready(tool) = &result
    {
        remember_ytdlp_if_active(&tool.path, cancel);
    }
    result
}

/// Чистое ядро поиска: проверка кандидатов вынесена в замыкание, чтобы
/// приоритет можно было тестировать без запуска процессов.
fn lookup_candidates(
    candidates: &[(YtDlpSource, PathBuf)],
    saved: Option<&Path>,
    mut validate: impl FnMut(&Path) -> bool,
) -> YtDlpLookup {
    let mut saved_failed = false;
    for (source, path) in candidates {
        if validate(path) {
            let saved_present = candidates
                .iter()
                .any(|(source, _)| *source == YtDlpSource::Saved);
            let saved_is_selected = saved.is_some_and(|saved_path| {
                candidate_key(saved_path) == candidate_key(path)
            });
            let stale_saved = if *source != YtDlpSource::Saved
                && saved.is_some()
                && !saved_is_selected
                && (saved_failed || !saved_present)
            {
                saved.map(Path::to_path_buf)
            } else {
                None
            };
            return YtDlpLookup::Ready(YtDlpTool {
                path: path.clone(),
                stale_saved,
            });
        }
        if *source == YtDlpSource::Saved {
            saved_failed = true;
        }
    }

    YtDlpLookup::Missing(YtDlpMissing {
        saved_path: saved.map(Path::to_path_buf),
    })
}

/// Проверяет файл через `yt-dlp --version`.
///
/// `run_process` уже запускает процесс без shell, без консольного окна,
/// с ограничением времени и убийством всего дерева при таймауте. `cancel`
/// позволяет прервать проверку при закрытии окна YouTube.
pub(crate) fn validate_ytdlp_cancellable(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<(), YtDlpError> {
    let output = run_process(
        path.as_os_str(),
        &[OsString::from("--version")],
        cancel,
        YTDLP_VERSION_TIMEOUT,
        None,
    )
    .map_err(|error| YtDlpError {
        details: match error {
            YoutubeError::Cancelled => "cancelled".to_string(),
            other => other.title().to_string(),
        },
    })?;

    if !output.success {
        let code = output
            .code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "?".to_string());
        let stderr = first_output_line(&output.stderr);
        let details = if stderr.is_empty() {
            format!("exit code {code}")
        } else {
            format!("exit code {code}: {stderr}")
        };
        return Err(YtDlpError { details });
    }

    if !is_valid_version_output(&output.stdout) {
        let got = first_output_line(&output.stdout);
        let details = if got.is_empty() {
            "empty --version output".to_string()
        } else {
            format!("unexpected --version output: {got}")
        };
        return Err(YtDlpError { details });
    }

    Ok(())
}

/// Проверяет, что `--version` вернул версию в формате yt-dlp:
/// дата `YYYY.MM.DD` и необязательные компоненты/суффиксы через
/// `.`, `-`, `_` или `+` (nightly-время, rc, build, dev и т.п.).
///
/// Это отсекает чужие программы с выводом вроде `v22.14.0` или `1.0`,
/// но не привязано к конкретным годам и известным версиям.
fn is_valid_version_output(stdout: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stdout);
    let Some(line) = text.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return false;
    };
    let bytes = line.as_bytes();
    if bytes.len() < 10 || bytes.len() > 128 {
        return false;
    }
    if bytes[4] != b'.' || bytes[7] != b'.' {
        return false;
    }
    for (index, byte) in bytes[..10].iter().enumerate() {
        if index == 4 || index == 7 {
            continue;
        }
        if !byte.is_ascii_digit() {
            return false;
        }
    }

    let month = u32::from(bytes[5] - b'0') * 10 + u32::from(bytes[6] - b'0');
    let day = u32::from(bytes[8] - b'0') * 10 + u32::from(bytes[9] - b'0');
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return false;
    }

    if bytes.len() == 10 {
        return true;
    }

    let suffix = &bytes[10..];
    if !matches!(suffix[0], b'.' | b'-' | b'_' | b'+') {
        return false;
    }
    let mut has_component = false;
    for &byte in suffix {
        if byte.is_ascii_alphanumeric() {
            has_component = true;
        } else if !matches!(byte, b'.' | b'-' | b'_' | b'+') {
            return false;
        }
    }
    has_component
}

fn first_output_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect::<String>()
}

fn cancelled_tool_error() -> YtDlpError {
    YtDlpError {
        details: "cancelled".to_string(),
    }
}

/// Проверяет и запоминает путь, выбранный пользователем вручную.
/// Отменённая проверка не должна попадать в кэш.
pub(crate) fn adopt_ytdlp_cancellable(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<(), YtDlpError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled_tool_error());
    }
    validate_ytdlp_cancellable(path, cancel)?;
    if !remember_ytdlp_if_active(path, cancel) {
        return Err(cancelled_tool_error());
    }
    Ok(())
}

#[derive(Debug)]
struct ProcessOutput {
    success: bool,
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_process(
    program: &OsStr,
    args: &[OsString],
    cancel: &AtomicBool,
    timeout: Duration,
    events: Option<&mpsc::Sender<DownloadEvent>>,
) -> Result<ProcessOutput, YoutubeError> {
    // Отмена могла прийти, пока предыдущий процесс завершался: новый не
    // запускаем вообще.
    if cancel.load(Ordering::Relaxed) {
        return Err(YoutubeError::Cancelled);
    }

    // Job Object создаём и настраиваем до spawn: если изоляция процесса не
    // удалась, yt-dlp вообще не должен запускаться.
    let job = ProcessJob::create().map_err(|err| {
        YoutubeError::ProcessFailed(format!(
            "could not create or configure the Job Object for yt-dlp: {err}"
        ))
    })?;

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            YoutubeError::NotInstalled
        } else {
            YoutubeError::ProcessFailed(format!("{}: {err}", program.to_string_lossy()))
        }
    })?;

    // Job Object с KILL_ON_JOB_CLOSE убивает всё дерево процессов: при
    // отмене/таймауте мы закрываем его явно, а при аварийном выходе
    // приложения — операционная система. Если процесс не удалось назначить
    // в job, дальше работать нельзя: дочерние процессы остались бы без
    // контроля, поэтому завершаем уже запущенный процесс и закрываем job.
    let job = match job {
        Some(job) => {
            if let Err(err) = job.assign(&child) {
                let error = YoutubeError::ProcessFailed(format!(
                    "could not assign yt-dlp to the Job Object: {err}"
                ));
                stop_process(&mut child, Some(job));
                return Err(error);
            }
            Some(job)
        }
        None => None,
    };

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| YoutubeError::ProcessFailed("no stdout pipe".to_string()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| YoutubeError::ProcessFailed("no stderr pipe".to_string()))?;

    // Читатели не join-ятся: результат приходит по каналу с ограниченным
    // ожиданием. Иначе унаследованный дочерним процессом пайп мог бы
    // заблокировать поток навсегда.
    //
    // Прогресс yt-dlp по умолчанию печатает в stderr, но маркер ищется в
    // обоих потоках: формат вывода не должен зависеть от версии yt-dlp.
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stdout_events = events.cloned();
    let stderr_events = events.cloned();
    thread::spawn(move || {
        let _ = stdout_tx.send(read_limited(stdout, MAX_CAPTURE_BYTES, stdout_events));
    });
    thread::spawn(move || {
        let _ = stderr_tx.send(read_limited(stderr, MAX_CAPTURE_BYTES, stderr_events));
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            stop_process(&mut child, job);
            return Err(YoutubeError::Cancelled);
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(err) => {
                stop_process(&mut child, job);
                return Err(YoutubeError::ProcessFailed(err.to_string()));
            }
        }

        if Instant::now() >= deadline {
            stop_process(&mut child, job);
            return Err(YoutubeError::Timeout);
        }

        thread::sleep(Duration::from_millis(50));
    };

    // Процесс вышел. Закрываем job до чтения пайпов: если потомок всё ещё
    // держит stdout/stderr, он будет убит, и читатели получат EOF.
    drop(job);

    let stdout = stdout_rx.recv_timeout(READER_GRACE).map_err(|_| {
        YoutubeError::ProcessFailed("stdout pipe did not close".to_string())
    })?;
    let stderr = stderr_rx.recv_timeout(READER_GRACE).map_err(|_| {
        YoutubeError::ProcessFailed("stderr pipe did not close".to_string())
    })?;

    Ok(ProcessOutput {
        success: status.success(),
        code: status.code(),
        stdout,
        stderr,
    })
}

/// Ограниченная остановка: сначала kill прямого процесса, затем закрытие Job
/// Object (на Windows) убивает всё дерево. Никаких бесконечных `wait()`.
fn stop_process(child: &mut Child, job: Option<ProcessJob>) {
    let _ = child.kill();
    wait_bounded(child);
    drop(job);
    wait_bounded(child);
}

fn wait_bounded(child: &mut Child) {
    let deadline = Instant::now() + STOP_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Windows Job Object. Пока дескриптор открыт, `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
/// гарантирует завершение всех процессов job'а при его закрытии.
#[cfg(windows)]
struct ProcessJob(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl ProcessJob {
    fn create() -> std::io::Result<Option<Self>> {
        use std::ffi::c_void;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            // Сохраняем ошибку до CloseHandle: он может перезаписать
            // последний код ошибки.
            let error = std::io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(error);
        }

        Ok(Some(Self(handle)))
    }

    fn assign(&self, child: &Child) -> std::io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        let ok = unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as _) };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessJob {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(not(windows))]
struct ProcessJob;

#[cfg(not(windows))]
impl ProcessJob {
    fn create() -> std::io::Result<Option<Self>> {
        Ok(None)
    }

    fn assign(&self, _child: &Child) -> std::io::Result<()> {
        Ok(())
    }
}

fn read_limited<R: Read>(
    reader: R,
    limit: usize,
    events: Option<mpsc::Sender<DownloadEvent>>,
) -> Vec<u8> {
    let mut reader = BufReader::new(reader);
    let mut captured = Vec::new();
    let mut line = Vec::new();

    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(events) = &events {
                    let text = String::from_utf8_lossy(&line);
                    if let Some(progress) = parse_progress_line(&text) {
                        let _ = events.send(DownloadEvent::Progress(progress));
                    }
                }

                if captured.len() < limit {
                    let remaining = limit - captured.len();
                    captured.extend_from_slice(&line[..line.len().min(remaining)]);
                }
            }
            Err(_) => break,
        }
    }

    captured
}

fn classify_failure(stderr: &str, code: Option<i32>) -> YoutubeError {
    let lower = stderr.to_ascii_lowercase();
    let detail = last_error_line(stderr);

    if lower.contains("javascript runtime")
        || lower.contains("js runtime")
        || lower.contains("n challenge")
        || lower.contains("nsig")
        || lower.contains("ejs")
        || lower.contains("deno")
        || lower.contains("node.js")
    {
        return YoutubeError::JsRuntimeRequired(detail);
    }

    if lower.contains("sign in to confirm")
        || lower.contains("not a bot")
        || lower.contains("confirm you're not a bot")
    {
        return YoutubeError::BotCheck(detail);
    }

    if lower.contains("requested format is not available")
        || lower.contains("no video formats found")
        || lower.contains("no such format")
        || lower.contains("format is not available")
    {
        return YoutubeError::FormatUnavailable;
    }

    if lower.contains("video unavailable")
        || lower.contains("private video")
        || lower.contains("members-only")
        || lower.contains("join this channel")
        || lower.contains("not available")
        || lower.contains("removed by the uploader")
    {
        return YoutubeError::Unavailable(detail);
    }

    if lower.contains("unsupported url") || lower.contains("is not a valid url") {
        return YoutubeError::InvalidUrl;
    }

    if detail.is_empty() {
        let code = code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        return YoutubeError::ProcessFailed(format!("yt-dlp exited with code {code}"));
    }

    YoutubeError::ProcessFailed(detail)
}

fn last_error_line(stderr: &str) -> String {
    let line = stderr
        .lines()
        .rev()
        .find(|line| line.contains("ERROR:"))
        .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("")
        .trim();

    line.chars().take(800).collect()
}

fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then_some(&text[start..=end])
}

#[derive(Debug, Deserialize)]
struct RawMetadata {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    uploader: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    is_live: Option<bool>,
    #[serde(default)]
    live_status: Option<String>,
    #[serde(default)]
    availability: Option<String>,
    #[serde(default)]
    has_drm: Option<bool>,
}

impl RawMetadata {
    fn into_metadata(self, requested_id: &str) -> Result<Metadata, YoutubeError> {
        if self.is_live.unwrap_or(false)
            || self
                .live_status
                .as_deref()
                .is_some_and(|status| matches!(status, "is_live" | "post_live"))
        {
            return Err(YoutubeError::LiveNotSupported);
        }

        if self.has_drm.unwrap_or(false) {
            return Err(YoutubeError::DrmNotSupported);
        }

        if self
            .availability
            .as_deref()
            .is_some_and(|value| {
                matches!(
                    value,
                    "private" | "premium" | "subscriber_only" | "needs_auth"
                )
            })
        {
            return Err(YoutubeError::Unavailable(
                "The video is not publicly available".to_string(),
            ));
        }

        let title = self
            .title
            .as_deref()
            .map(clean_text)
            .filter(|title| !title.is_empty())
            .ok_or_else(|| YoutubeError::InvalidJson("metadata has no title".to_string()))?;

        let artist = [self.artist, self.uploader, self.channel]
            .into_iter()
            .flatten()
            .map(|value| clean_text(&value))
            .find(|value| !value.is_empty());

        let duration = self.duration.and_then(|seconds| {
            if seconds.is_finite() && seconds >= 0.0 {
                Some(Duration::from_secs_f64(seconds.min(30.0 * 24.0 * 3600.0)))
            } else {
                None
            }
        });

        let id = self
            .id
            .as_deref()
            .map(clean_text)
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| requested_id.to_string());

        Ok(Metadata {
            id,
            title,
            artist,
            duration,
            cover: None,
        })
    }
}

fn clean_text(value: &str) -> String {
    value
        .split('\0')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Временный каталог для JSON/обложки/аудио. Аудио живёт здесь только до
/// проверки и копирования в `Downloads`; `Drop` удаляет каталог на успехе,
/// отмене и ошибке.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(video_id: &str) -> Result<Self, YoutubeError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut path = std::env::temp_dir();
        path.push(format!(
            "endless_dream_youtube_{video_id}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&path)
            .map_err(|err| YoutubeError::ProcessFailed(err.to_string()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const ID: &str = "dQw4w9WgXcQ";

    #[test]
    fn accepts_watch_link_and_normalizes_it() {
        let parsed = parse_video_url(&format!(
            "https://www.youtube.com/watch?v={ID}&t=42"
        ))
        .unwrap();
        assert_eq!(parsed.id, ID);
        assert_eq!(
            parsed.url,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }

    #[test]
    fn accepts_short_links_and_shorts() {
        for input in [
            format!("https://youtu.be/{ID}?t=10"),
            format!("https://www.youtube.com/shorts/{ID}"),
            format!("https://m.youtube.com/watch?v={ID}"),
            format!("https://music.youtube.com/watch?v={ID}"),
        ] {
            let parsed = parse_video_url(&input).unwrap();
            assert_eq!(parsed.id, ID);
            assert_eq!(
                parsed.url,
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
            );
        }
    }

    #[test]
    fn trims_surrounding_whitespace() {
        let parsed =
            parse_video_url(&format!("  https://youtu.be/{ID}  ")).unwrap();
        assert_eq!(parsed.id, ID);
    }

    #[test]
    fn accepts_radio_mix_link_and_drops_playlist_params() {
        let parsed = parse_video_url(&format!(
            "https://www.youtube.com/watch?v={ID}&list=RD{ID}&start_radio=1"
        ))
        .unwrap();
        assert_eq!(parsed.id, ID);
        assert_eq!(
            parsed.url,
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }

    #[test]
    fn accepts_watch_link_with_extra_params() {
        for input in [
            format!("https://www.youtube.com/watch?v={ID}"),
            format!("https://www.youtube.com/watch?v={ID}&index=2&pp=ygUJdGVzdA%3D%3D"),
            format!("https://www.youtube.com/watch?v={ID}&list=PL123&index=5&t=42s"),
        ] {
            let parsed = parse_video_url(&input).unwrap();
            assert_eq!(parsed.id, ID);
            assert_eq!(
                parsed.url,
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
            );
        }
    }

    #[test]
    fn accepts_clean_and_short_links() {
        for input in [
            format!("https://www.youtube.com/watch?v={ID}"),
            format!("https://youtu.be/{ID}"),
        ] {
            let parsed = parse_video_url(&input).unwrap();
            assert_eq!(parsed.id, ID);
            assert_eq!(
                parsed.url,
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
            );
        }
    }

    #[test]
    fn rejects_playlists_without_video_id() {
        for input in [
            "https://www.youtube.com/playlist?list=PL123".to_string(),
            "https://music.youtube.com/playlist?list=PL123".to_string(),
            "https://www.youtube.com/watch?list=PL123".to_string(),
            "https://youtu.be/?list=PL123".to_string(),
        ] {
            assert!(
                matches!(
                    parse_video_url(&input),
                    Err(YoutubeError::PlaylistNotSupported) | Err(YoutubeError::InvalidUrl)
                ),
                "input should be rejected: {input}"
            );
        }
    }

    #[test]
    fn rejects_channels_search_and_foreign_urls() {
        for input in [
            "https://www.youtube.com/@channel".to_string(),
            "https://www.youtube.com/results?search_query=test".to_string(),
            "https://www.youtube.com/".to_string(),
            format!("https://example.com/watch?v={ID}"),
            format!("https://youtube.com.evil.example/watch?v={ID}"),
            "javascript:alert(1)".to_string(),
            "file:///C:/video.mp4".to_string(),
        ] {
            assert!(
                parse_video_url(&input).is_err(),
                "input should be rejected: {input}"
            );
        }
    }

    #[test]
    fn rejects_bad_video_ids() {
        for input in [
            "https://www.youtube.com/watch?v=short".to_string(),
            "https://www.youtube.com/watch?v=dQw4w9WgXc".to_string(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ!".to_string(),
            "https://www.youtube.com/watch".to_string(),
            "https://youtu.be/".to_string(),
        ] {
            assert!(
                matches!(parse_video_url(&input), Err(YoutubeError::InvalidUrl)),
                "input should be invalid: {input}"
            );
        }
    }

    #[test]
    fn rejects_live_path() {
        assert!(matches!(
            parse_video_url(&format!("https://www.youtube.com/live/{ID}")),
            Err(YoutubeError::LiveNotSupported)
        ));
    }

    #[test]
    fn parses_metadata_json() {
        let json = format!(
            r#"{{
                "id": "{ID}",
                "title": "  Test video  ",
                "uploader": "Uploader",
                "channel": "Channel",
                "duration": 212.5,
                "thumbnail": "https://example.invalid/never-used.jpg",
                "thumbnails": [
                    {{"url": "https://example.invalid/never-used.jpg", "width": 1280}}
                ],
                "is_live": false,
                "availability": "public"
            }}"#
        );
        let raw: RawMetadata = serde_json::from_str(&json).unwrap();
        let metadata = raw.into_metadata(ID).unwrap();

        assert_eq!(metadata.id, ID);
        assert_eq!(metadata.title, "Test video");
        assert_eq!(metadata.artist.as_deref(), Some("Uploader"));
        assert_eq!(metadata.duration, Some(Duration::from_secs_f64(212.5)));
        assert!(metadata.cover.is_none());
    }

    #[test]
    fn falls_back_to_channel_for_artist() {
        let json = format!(
            r#"{{"id":"{ID}","title":"T","channel":"Channel","duration":null}}"#
        );
        let raw: RawMetadata = serde_json::from_str(&json).unwrap();
        let metadata = raw.into_metadata(ID).unwrap();
        assert_eq!(metadata.artist.as_deref(), Some("Channel"));
        assert_eq!(metadata.duration, None);
    }

    #[test]
    fn rejects_live_or_drm_metadata() {
        let live = format!(r#"{{"id":"{ID}","title":"T","is_live":true}}"#);
        let raw: RawMetadata = serde_json::from_str(&live).unwrap();
        assert!(matches!(
            raw.into_metadata(ID),
            Err(YoutubeError::LiveNotSupported)
        ));

        let drm = format!(r#"{{"id":"{ID}","title":"T","has_drm":true}}"#);
        let raw: RawMetadata = serde_json::from_str(&drm).unwrap();
        assert!(matches!(
            raw.into_metadata(ID),
            Err(YoutubeError::DrmNotSupported)
        ));
    }

    #[test]
    fn rejects_metadata_without_title() {
        let json = format!(r#"{{"id":"{ID}","duration":10}}"#);
        let raw: RawMetadata = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            raw.into_metadata(ID),
            Err(YoutubeError::InvalidJson(_))
        ));
    }

    #[test]
    fn extracts_json_from_surrounding_output() {
        let text = "noise\n{\"id\":\"x\"}\nwarning";
        assert_eq!(extract_json_object(text), Some("{\"id\":\"x\"}"));
        assert_eq!(extract_json_object("no json"), None);
    }

    #[test]
    fn classifies_javascript_runtime_errors() {
        let error = classify_failure(
            "ERROR: [youtube] abc: No supported JavaScript runtime found",
            Some(1),
        );
        assert!(matches!(error, YoutubeError::JsRuntimeRequired(_)));
    }

    #[test]
    fn classifies_bot_check_and_unavailable() {
        assert!(matches!(
            classify_failure(
                "ERROR: Sign in to confirm you're not a bot",
                Some(1)
            ),
            YoutubeError::BotCheck(_)
        ));
        assert!(matches!(
            classify_failure("ERROR: Video unavailable", Some(1)),
            YoutubeError::Unavailable(_)
        ));
    }

    #[test]
    fn cover_url_is_built_only_from_validated_video_id() {
        assert_eq!(
            cover_url(ID).as_deref(),
            Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg")
        );
        assert!(cover_url("short").is_none());
        assert!(cover_url("dQw4w9WgXc!").is_none());
        assert!(cover_url("").is_none());
    }

    #[test]
    fn cover_is_decoded_from_memory_bytes() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let raw = png.into_inner();

        let cover =
            decode_cover_bytes(raw.clone()).expect("PNG из памяти должен декодироваться");
        assert_eq!((cover.width, cover.height), (2, 2));
        assert_eq!(cover.rgba.len(), 2 * 2 * 4);
        assert_eq!(cover.bytes, raw);
        assert!(cover.rgba.chunks_exact(4).all(|pixel| pixel == [255, 0, 0, 255]));

        assert!(decode_cover_bytes(Vec::new()).is_none());
        assert!(decode_cover_bytes(vec![0; 128]).is_none());
        assert!(decode_cover_bytes(vec![0; MAX_COVER_BYTES as usize + 1]).is_none());
    }

    #[test]
    fn remaining_timeout_expires_at_deadline() {
        let deadline = Instant::now() + Duration::from_secs(10);
        let remaining = remaining_timeout(deadline).unwrap();
        assert!(remaining > Duration::ZERO && remaining <= Duration::from_secs(10));

        let past = Instant::now() - Duration::from_millis(1);
        assert!(matches!(
            remaining_timeout(past),
            Err(YoutubeError::Timeout)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn cancel_kills_grandchild_process_tree() {
        let temp = std::env::temp_dir().join(format!(
            "endless_dream_job_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).unwrap();
        let pid_file = temp.join("pid.txt");
        let script = format!(
            "$p = Start-Process -FilePath ping -ArgumentList '-n','60','127.0.0.1' \
             -PassThru -WindowStyle Hidden; Set-Content -LiteralPath '{}' -Value $p.Id; \
             Wait-Process -Id $p.Id",
            pid_file.display()
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker = thread::spawn(move || {
            run_process(
                OsStr::new("powershell.exe"),
                &[
                    OsString::from("-NoProfile"),
                    OsString::from("-Command"),
                    OsString::from(script),
                ],
                &worker_cancel,
                Duration::from_secs(30),
                None,
            )
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Some(pid) = fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "grandchild pid file not written");
            thread::sleep(Duration::from_millis(50));
        };

        cancel.store(true, Ordering::Relaxed);
        let result = worker.join().unwrap();
        assert!(matches!(result, Err(YoutubeError::Cancelled)));

        thread::sleep(Duration::from_millis(300));
        let check = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) \
                     {{ 'alive' }} else {{ 'dead' }}"
                ),
            ])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&check.stdout);
        if text.trim() != "dead" {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .output();
        }
        let _ = fs::remove_dir_all(&temp);
        assert_eq!(text.trim(), "dead", "grandchild survived job close");
    }

    #[test]
    fn run_process_checks_cancel_before_spawn() {
        let cancel = AtomicBool::new(true);
        let error = run_process(
            OsStr::new("definitely-not-a-real-program"),
            &[],
            &cancel,
            Duration::from_secs(1),
            None,
        )
        .unwrap_err();
        // Если бы проверка стояла после spawn, вернулась бы NotInstalled.
        assert!(matches!(error, YoutubeError::Cancelled));
    }

    // ---------- Stage 2: формат, прогресс, сохранение ----------

    fn test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "endless_dream_download_{name}_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn part_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("part"))
            })
            .collect()
    }

    #[test]
    fn download_format_is_limited_to_m4a_aac() {
        assert!(DOWNLOAD_FORMAT.starts_with("bestaudio"));
        assert!(DOWNLOAD_FORMAT.contains("[ext=m4a]"));
        assert!(DOWNLOAD_FORMAT.contains("[acodec^=mp4a]"));
        assert!(!DOWNLOAD_FORMAT.contains("webm"));
        assert!(!DOWNLOAD_FORMAT.contains("opus"));
    }

    #[test]
    fn download_args_are_strict_and_have_no_shell_or_cookies() {
        let args = download_args(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            Path::new("audio.%(ext)s"),
        );
        let text: Vec<&str> = args
            .iter()
            .filter_map(|arg| arg.to_str())
            .collect();

        assert!(text.contains(&"--ignore-config"));
        assert!(text.contains(&"--no-playlist"));
        assert!(text.contains(&"--color"));
        assert!(text.contains(&"never"));
        assert!(text.contains(&"--encoding"));
        assert!(text.contains(&"utf-8"));
        assert!(text.contains(&"--newline"));
        assert!(text.contains(&"--progress"));
        assert!(text.contains(&"--progress-template"));
        assert!(text.contains(&DOWNLOAD_FORMAT));
        assert_eq!(text.last().copied(), Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(text.iter().any(|arg| *arg == "--"));
        assert!(!text.iter().any(|arg| arg.contains("--cookies")));
        assert!(!text.iter().any(|arg| arg.contains("-x") || *arg == "--extract-audio"));
        assert!(!text.iter().any(|arg| arg.contains("cmd") || arg.contains("/C")));
        assert!(text.iter().any(|arg| arg.contains(PROGRESS_MARKER)));
    }

    #[test]
    fn parses_machine_progress_fields() {
        let progress = parse_progress_line(
            "EDPROGRESS;1048576;2097152;NA;524288.0;4\n",
        )
        .unwrap();
        assert_eq!(progress.downloaded, Some(1_048_576));
        assert_eq!(progress.total, Some(2_097_152));
        assert_eq!(progress.speed, Some(524_288.0));
        assert_eq!(progress.eta, Some(4));
        assert_eq!(progress.fraction(), Some(0.5));
    }

    #[test]
    fn progress_uses_estimate_and_tolerates_prefixes() {
        let estimated = parse_progress_line(
            "[download] EDPROGRESS;50;NA;100;NA;NA",
        )
        .unwrap();
        assert_eq!(estimated.downloaded, Some(50));
        assert_eq!(estimated.total, Some(100));
        assert_eq!(estimated.fraction(), Some(0.5));
        assert!(parse_progress_line("Downloading 42% of 3.2 MiB").is_none());
        assert!(parse_progress_line("EDPROGRESS;").is_none());
    }

    #[test]
    fn read_limited_captures_output_and_emits_progress() {
        let data = b"noise\nEDPROGRESS;10;100;NA;5.5;3\nmore\n";
        let (sender, receiver) = mpsc::channel();
        let captured = read_limited(
            std::io::Cursor::new(data.as_slice()),
            1024,
            Some(sender),
        );

        assert_eq!(captured.as_slice(), data.as_slice());
        match receiver.try_recv().unwrap() {
            DownloadEvent::Progress(progress) => {
                assert_eq!(progress.downloaded, Some(10));
                assert_eq!(progress.total, Some(100));
                assert_eq!(progress.eta, Some(3));
            }
            DownloadEvent::Finished(_) => panic!("unexpected finish event"),
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn safe_file_stem_removes_invalid_characters_and_extremes() {
        assert_eq!(
            safe_file_stem("A/B:C*D?E\"F<G>H|I"),
            "A_B_C_D_E_F_G_H_I"
        );
        assert_eq!(safe_file_stem("  Two   spaces  "), "Two spaces");
        assert_eq!(safe_file_stem("Song."), "Song");
        assert_eq!(safe_file_stem(""), "YouTube");
        assert_eq!(safe_file_stem("   ...   "), "YouTube");
        assert_eq!(safe_file_stem(&"a".repeat(300)).chars().count(), 80);
        assert_eq!(safe_file_stem("line\nbreak\t"), "line_break_");
    }

    #[test]
    fn windows_reserved_names_are_escaped() {
        for name in ["CON", "con", "PRN", "AUX", "NUL", "COM1", "LPT9"] {
            assert!(is_windows_reserved_name(name), "{name} is reserved");
            assert!(safe_file_stem(name).ends_with('_'));
        }
        for name in ["COM0", "COM10", "LPT0", "console", "CONSOLE"] {
            assert!(!is_windows_reserved_name(name), "{name} is not reserved");
        }
    }

    #[test]
    fn unique_destination_never_overwrites_existing_files() {
        let dir = test_dir("unique");
        let first = unique_destination(&dir, "Track [id]", "m4a").unwrap();
        assert_eq!(first.file_name().unwrap(), "Track [id].m4a");
        fs::write(&first, b"user").unwrap();

        let second = unique_destination(&dir, "Track [id]", "m4a").unwrap();
        assert_eq!(second.file_name().unwrap(), "Track [id] (2).m4a");

        // Занятый `.part` тоже резервирует имя: иначе две загрузки могли бы
        // писать в один временный файл.
        fs::write(part_path(&second), b"partial").unwrap();
        let third = unique_destination(&dir, "Track [id]", "m4a").unwrap();
        assert_eq!(third.file_name().unwrap(), "Track [id] (3).m4a");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_downloaded_audio_accepts_only_non_empty_m4a() {
        let dir = test_dir("find");
        fs::write(dir.join("audio.m4a"), b"audio").unwrap();
        fs::write(dir.join("audio.m4a.part"), b"partial").unwrap();
        fs::write(dir.join("audio.webm"), b"webm").unwrap();
        fs::write(dir.join("audio.opus"), b"opus").unwrap();

        assert_eq!(find_downloaded_audio(&dir), Some(dir.join("audio.m4a")));

        fs::write(dir.join("audio.m4a"), b"").unwrap();
        assert_eq!(find_downloaded_audio(&dir), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_dir_is_removed_on_drop() {
        let temp = TempDir::new(ID).unwrap();
        let path = temp.path().to_path_buf();
        fs::write(path.join("audio.m4a"), b"audio").unwrap();
        assert!(path.exists());

        drop(temp);
        assert!(!path.exists());
    }

    #[test]
    fn finalize_download_saves_file_and_never_overwrites() {
        let dir = test_dir("finalize");
        let source = dir.join("source.m4a");
        fs::write(&source, b"\0\0\0\x18ftypM4A \0\0\0\0M4A mp42isompayload").unwrap();
        let cancel = AtomicBool::new(false);

        let first = finalize_download_in(
            &source,
            &dir,
            ID,
            "Title",
            "Artist",
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(first.file_name().unwrap(), "Title [dQw4w9WgXcQ].m4a");
        assert!(first.exists());
        assert!(fs::metadata(&first).unwrap().len() > 0);
        assert!(part_files(&dir).is_empty());

        // Пользовательский файл с тем же именем не должен быть перезаписан.
        fs::write(&first, b"user file").unwrap();
        let second = finalize_download_in(
            &source,
            &dir,
            ID,
            "Title",
            "Artist",
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(second.file_name().unwrap(), "Title [dQw4w9WgXcQ] (2).m4a");
        assert_eq!(fs::read(&first).unwrap(), b"user file");
        assert!(part_files(&dir).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_download_cancels_without_leaving_partial_file() {
        let dir = test_dir("cancel");
        let source = dir.join("source.m4a");
        fs::write(&source, b"payload").unwrap();
        let cancel = AtomicBool::new(true);

        let error = finalize_download_in(
            &source,
            &dir,
            ID,
            "Title",
            "Artist",
            None,
            &cancel,
        )
        .unwrap_err();

        assert!(matches!(error, YoutubeError::Cancelled));
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .all(|entry| entry.file_name().to_string_lossy() == "source.m4a")
        );
        assert!(part_files(&dir).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_download_rejects_empty_source() {
        let dir = test_dir("empty");
        let source = dir.join("source.m4a");
        fs::write(&source, b"").unwrap();
        let cancel = AtomicBool::new(false);

        let error = finalize_download_in(
            &source,
            &dir,
            ID,
            "Title",
            "Artist",
            None,
            &cancel,
        )
        .unwrap_err();

        assert!(matches!(error, YoutubeError::ProcessFailed(_)));
        assert!(part_files(&dir).is_empty());
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .all(|entry| entry.file_name().to_string_lossy() == "source.m4a")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_download_format_is_reported() {
        let error = classify_failure(
            "ERROR: [youtube] abc: Requested format is not available",
            Some(1),
        );
        assert!(matches!(error, YoutubeError::FormatUnavailable));
    }

    #[cfg(windows)]
    #[test]
    fn run_process_times_out_without_hanging() {
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let error = run_process(
            OsStr::new("powershell.exe"),
            &[
                OsString::from("-NoProfile"),
                OsString::from("-Command"),
                OsString::from("Start-Sleep -Seconds 30"),
            ],
            &cancel,
            Duration::from_millis(300),
            None,
        )
        .unwrap_err();

        assert!(matches!(error, YoutubeError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    fn ytdlp_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "endless_dream_ytdlp_{name}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch_file(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"test").unwrap();
    }

    #[test]
    fn ytdlp_candidates_follow_required_priority() {
        let root = ytdlp_test_dir("order");
        let override_path = root.join("override").join("yt-dlp.exe");
        let next_to_exe = root.join("app").join("yt-dlp.exe");
        let saved = root.join("saved").join("yt-dlp.exe");
        let downloads = root.join("Downloads").join("yt-dlp.exe");
        let path_one = root.join("path_one").join("yt-dlp.exe");
        let path_two = root.join("path_two").join("yt-dlp.exe");
        for path in [
            &override_path,
            &next_to_exe,
            &saved,
            &downloads,
            &path_one,
            &path_two,
        ] {
            touch_file(path);
        }
        let path_var = std::env::join_paths([
            path_one.parent().unwrap(),
            path_two.parent().unwrap(),
        ])
        .unwrap();

        let candidates = candidate_paths(
            Some(&override_path),
            Some(&next_to_exe),
            Some(&saved),
            Some(&downloads),
            Some(path_var.as_os_str()),
        );

        let sources: Vec<_> = candidates.iter().map(|(source, _)| *source).collect();
        assert_eq!(
            sources,
            vec![
                YtDlpSource::Override,
                YtDlpSource::NextToExe,
                YtDlpSource::Saved,
                YtDlpSource::Downloads,
                YtDlpSource::Path,
                YtDlpSource::Path,
            ]
        );
        assert_eq!(candidates[0].1, override_path);
        assert_eq!(candidates[1].1, next_to_exe);
        assert_eq!(candidates[2].1, saved);
        assert_eq!(candidates[3].1, downloads);
        assert_eq!(candidates[4].1, path_one);
        assert_eq!(candidates[5].1, path_two);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ytdlp_candidates_skip_missing_and_duplicate_paths() {
        let root = ytdlp_test_dir("dedupe");
        let existing = root.join("app").join("yt-dlp.exe");
        touch_file(&existing);
        let missing = root.join("missing").join("yt-dlp.exe");

        let candidates = candidate_paths(
            None,
            Some(&existing),
            Some(&existing),
            Some(&missing),
            None,
        );

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, YtDlpSource::NextToExe);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lookup_uses_first_working_candidate() {
        let root = ytdlp_test_dir("first");
        let next_to_exe = root.join("app").join("yt-dlp.exe");
        let saved = root.join("saved").join("yt-dlp.exe");
        let downloads = root.join("Downloads").join("yt-dlp.exe");
        for path in [&next_to_exe, &saved, &downloads] {
            touch_file(path);
        }
        let candidates = candidate_paths(
            None,
            Some(&next_to_exe),
            Some(&saved),
            Some(&downloads),
            None,
        );

        let result = lookup_candidates(&candidates, Some(&saved), |path| {
            path == next_to_exe
        });
        match result {
            YtDlpLookup::Ready(tool) => {
                assert_eq!(tool.path, next_to_exe);
                assert_eq!(tool.stale_saved, None);
            }
            YtDlpLookup::Missing(_) => panic!("expected Ready"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lookup_reports_stale_saved_path_but_uses_fallback() {
        let root = ytdlp_test_dir("stale");
        let saved = root.join("saved").join("yt-dlp.exe");
        let downloads = root.join("Downloads").join("yt-dlp.exe");
        touch_file(&saved);
        touch_file(&downloads);
        let candidates =
            candidate_paths(None, None, Some(&saved), Some(&downloads), None);

        // Сохранённый файл существует, но не проходит проверку.
        let result = lookup_candidates(&candidates, Some(&saved), |path| {
            path == downloads
        });
        match result {
            YtDlpLookup::Ready(tool) => {
                assert_eq!(tool.path, downloads);
                assert_eq!(tool.stale_saved.as_deref(), Some(saved.as_path()));
            }
            YtDlpLookup::Missing(_) => panic!("expected Ready fallback"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lookup_warns_when_saved_path_missing_but_fallback_works() {
        let root = ytdlp_test_dir("stale_missing");
        let downloads = root.join("Downloads").join("yt-dlp.exe");
        touch_file(&downloads);
        let missing_saved = root.join("saved").join("yt-dlp.exe");
        let candidates =
            candidate_paths(None, None, Some(&missing_saved), Some(&downloads), None);

        let result = lookup_candidates(&candidates, Some(&missing_saved), |path| {
            path == downloads
        });
        match result {
            YtDlpLookup::Ready(tool) => {
                assert_eq!(tool.path, downloads);
                assert_eq!(
                    tool.stale_saved.as_deref(),
                    Some(missing_saved.as_path())
                );
            }
            YtDlpLookup::Missing(_) => panic!("expected Ready fallback"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lookup_reports_missing_tool_and_saved_path() {
        let saved = PathBuf::from(r"C:\nowhere\yt-dlp.exe");
        let result = lookup_candidates(&[], Some(&saved), |_| false);

        match result {
            YtDlpLookup::Missing(missing) => {
                assert_eq!(missing.saved_path.as_deref(), Some(saved.as_path()));
            }
            YtDlpLookup::Ready(_) => panic!("expected Missing"),
        }
    }

    #[test]
    fn version_output_validation_accepts_ytdlp_versions_only() {
        for output in [
            b"2024.12.06".as_slice(),
            b"2024.12.06\n",
            b"2025.01.15.232929\r\n",
            b"2031.07.19",
            b"2024.12.06-rc1",
            b"2024.12.06+build.7",
            b"2024.12.06_dev",
            b"2024.12.06.dev0",
            b"2024.12.06-nightly",
            b"2024.12.06+dev.20250101",
        ] {
            assert!(
                is_valid_version_output(output),
                "expected valid: {:?}",
                String::from_utf8_lossy(output)
            );
        }

        for output in [
            b"".as_slice(),
            b"\n\n",
            b"v22.14.0",
            b"1.0",
            b"22.14.0",
            b"2024.12.6",
            b"2024.13.06",
            b"2024.12.32",
            b"2024.12.06.",
            b"Microsoft Windows [Version 10.0.1]",
            b"C:\\Users\\me> yt-dlp --version",
            b"yt-dlp",
        ] {
            assert!(
                !is_valid_version_output(output),
                "expected invalid: {:?}",
                String::from_utf8_lossy(output)
            );
        }
    }

    #[test]
    fn validate_rejects_missing_executable() {
        let path = std::env::temp_dir().join(format!(
            "endless_dream_missing_ytdlp_{}.exe",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let cancel = AtomicBool::new(false);
        assert!(validate_ytdlp_cancellable(&path, &cancel).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn validate_rejects_non_executable_file() {
        let root = ytdlp_test_dir("invalid");
        let path = root.join("yt-dlp.exe");
        fs::write(&path, b"not a real executable").unwrap();

        let cancel = AtomicBool::new(false);
        assert!(validate_ytdlp_cancellable(&path, &cancel).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn downloads_dir_uses_known_folder_api() {
        let downloads = system_downloads_dir().expect("Downloads should be resolvable");
        assert!(downloads.is_absolute());
        assert!(downloads.is_dir());
    }
}
