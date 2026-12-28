//! Загрузка и установка локального движка (`transcribe.cpp 0.6.0 Vulkan`) и модели (`GigaAM-Dev Q8_0`).
//!
//! - Потоковая загрузка с прогрессом и мгновенной отменой.
//! - Строгая проверка SHA-256 ДО переноса в рабочую папку: битый или неполный файл никогда не подменит рабочий.
//! - Безопасная распаковка tar.gz: запрещены `..`, абсолютные пути, ссылки и выход за префикс архива.
//! - На Windows замена файла атомарна (`MoveFileExW` с `MOVEFILE_REPLACE_EXISTING`).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use super::spec::{
    file_mtime_secs, hex_lower, model_manifest_path, runtime_manifest_path, sha256_file, verify_contract, verify_model,
    verify_runtime, FileStamp, InstallSources, ModelManifest, RuntimeManifest, CORE_RUNTIME_FILES, MODEL_FILENAME, MODEL_NAME,
    RUNTIME_ARCHIVE_PREFIX, RUNTIME_HEADER_HASH, RUNTIME_VERSION,
};
use crate::config::{Paths, ProxyKind};

/// Таймаут ожидания HTTP-заголовков при скачивании.
const HEADERS_TIMEOUT: Duration = Duration::from_secs(30);
/// Таймаут тишины между порциями данных.
const CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
/// Общий потолок времени на скачивание одного файла (защита от «вечного» 1 байт/с).
const TOTAL_FILE_TIMEOUT: Duration = Duration::from_secs(20 * 60);

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Настройки прокси для загрузчика; при `ProxyKind::Auto` вид определяется до скачивания.
#[derive(Debug, Clone)]
pub struct InstallProxy {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub pass: Option<String>,
    pub probe_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStage {
    Runtime,
    ExtractingRuntime,
    Model,
    Verifying,
}

impl InstallStage {
    pub fn label(self) -> &'static str {
        match self {
            InstallStage::Runtime => "Скачиваю движок",
            InstallStage::ExtractingRuntime => "Распаковываю движок",
            InstallStage::Model => "Скачиваю GigaAM-Dev Q8_0",
            InstallStage::Verifying => "Проверяю целостность",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallProgress {
    pub stage: InstallStage,
    pub step: u8,
    pub steps: u8,
    pub downloaded: u64,
    pub total: u64,
    pub percent: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Cancelled,
    Network(String),
    Checksum(String),
    Extract(String),
    Io(String),
}

impl InstallError {
    pub fn words(&self) -> String {
        match self {
            InstallError::Cancelled => "Загрузка отменена".into(),
            InstallError::Network(s)
            | InstallError::Checksum(s)
            | InstallError::Extract(s)
            | InstallError::Io(s) => s.clone(),
        }
    }
}

/// Атомарная замена файла на Windows (`MoveFileExW` с перезаписью).
fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("не создать папку {}: {e}", parent.display()))?;
    }
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
        let to_wide = |p: &Path| -> Vec<u16> {
            use std::os::windows::ffi::OsStrExt;
            p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
        };
        let s = to_wide(src);
        let d = to_wide(dst);
        unsafe {
            MoveFileExW(PCWSTR(s.as_ptr()), PCWSTR(d.as_ptr()), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
                .map_err(|e| format!("не сохранить {}: {e}", dst.display()))?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst).map_err(|e| format!("не сохранить {}: {e}", dst.display()))
    }
}

/// Межпроцессная блокировка папки установки: GUI и `verba local install` не мешают друг другу.
struct InstallLock {
    _file: File,
    path: PathBuf,
}

impl InstallLock {
    fn acquire(local_dir: &Path) -> Result<Self, InstallError> {
        fs::create_dir_all(local_dir).map_err(|e| InstallError::Io(format!("не создать папку local: {e}")))?;
        let path = local_dir.join(".install.lock");
        let mut opts = OpenOptions::new();
        opts.write(true).create(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }
        let file = opts.open(&path).map_err(|e| {
            if e.raw_os_error() == Some(32) || e.raw_os_error() == Some(33) {
                InstallError::Io("установка уже идёт в другом окне Verba → дождись её окончания".into())
            } else {
                InstallError::Io(format!("не занять блокировку установки: {e}"))
            }
        })?;
        Ok(Self { _file: file, path })
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Удаляет старые резервные папки `runtime.old*`, оставшиеся после обновления при загруженной DLL.
pub fn cleanup_stale_runtime_backups(paths: &Paths) {
    let dir = paths.local_dir();
    let Ok(entries) = fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("runtime.old") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn unique_tag() -> String {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{ts}-{seq}", std::process::id())
}

/// Дождаться поднятия флага отмены для `tokio::select!`.
async fn wait_cancelled(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

/// Определяет фактический URL прокси; при `ProxyKind::Auto` ждёт короткой пробы протокола.
async fn resolve_proxy_url(proxy: Option<&InstallProxy>, cancel: &AtomicBool) -> Result<Option<String>, InstallError> {
    let Some(p) = proxy else { return Ok(None) };
    let kind = match p.kind {
        ProxyKind::Auto => {
            let probe = crate::net::detect_proxy_kind(
                &p.probe_url,
                &p.host,
                p.port,
                p.user.as_deref(),
                p.pass.as_deref(),
                Duration::from_secs(6),
            );
            tokio::select! {
                biased;
                _ = wait_cancelled(cancel) => return Err(InstallError::Cancelled),
                detected = probe => detected.unwrap_or(ProxyKind::Http),
            }
        }
        k => k,
    };
    Ok(Some(crate::net::proxy::proxy_url(kind, &p.host, p.port, p.user.as_deref(), p.pass.as_deref())))
}

/// Строит клиент reqwest с учётом прокси (если задан) и таймаутом подключения.
fn build_client(proxy: Option<&str>) -> Result<reqwest::Client, InstallError> {
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent(format!("Verba/{}", env!("CARGO_PKG_VERSION")));
    if let Some(p) = proxy {
        let px = reqwest::Proxy::all(p).map_err(|e| InstallError::Network(format!("прокси не разобран ({e}) → проверь настройки прокси")))?;
        b = b.proxy(px);
    }
    b.build().map_err(|e| InstallError::Network(format!("сетевой клиент загрузки не создан: {e}")))
}

struct DownloadTarget<'a> {
    url: &'a str,
    expected_sha256: &'a str,
    expected_bytes: u64,
    part_path: &'a Path,
    stage: InstallStage,
    step: u8,
    steps: u8,
}

/// Потоковая загрузка одного файла во временный `.part` с подсчётом SHA-256 на лету и мгновенной отменой.
async fn download_verified(
    client: &reqwest::Client,
    target: DownloadTarget<'_>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(InstallProgress),
) -> Result<u64, InstallError> {
    let DownloadTarget { url, expected_sha256, expected_bytes, part_path, stage, step, steps } = target;
    if cancel.load(Ordering::Relaxed) {
        return Err(InstallError::Cancelled);
    }
    if let Some(parent) = part_path.parent() {
        fs::create_dir_all(parent).map_err(|e| InstallError::Io(format!("не создать папку загрузок: {e}")))?;
    }
    let _ = fs::remove_file(part_path);

    let deadline = Instant::now() + TOTAL_FILE_TIMEOUT;
    on_progress(InstallProgress { stage, step, steps, downloaded: 0, total: expected_bytes, percent: 0 });

    let send_fut = tokio::time::timeout(HEADERS_TIMEOUT, client.get(url).send());
    let mut resp = tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => return Err(InstallError::Cancelled),
        r = send_fut => match r {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => {
                return Err(InstallError::Network(format!(
                    "{}: {} → проверь интернет и нажми «Скачать снова»",
                    stage.label(),
                    crate::net::words::reqwest_why(&e)
                )));
            }
            Err(_) => {
                return Err(InstallError::Network(format!(
                    "{}: сервер не ответил за 30 с → проверь сеть или прокси",
                    stage.label()
                )));
            }
        }
    };
    let status = resp.status();
    if !status.is_success() {
        return Err(InstallError::Network(format!(
            "{}: сервер ответил {} → попробуй позже или проверь прокси",
            stage.label(),
            status.as_u16()
        )));
    }
    let total = resp.content_length().filter(|&n| n > 0).unwrap_or(expected_bytes);
    let mut file = File::create(part_path).map_err(|e| InstallError::Io(format!("не создать временный файл: {e}")))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut last_pct: u8 = 255;

    on_progress(InstallProgress { stage, step, steps, downloaded: 0, total, percent: 0 });

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = fs::remove_file(part_path);
            return Err(InstallError::Cancelled);
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            drop(file);
            let _ = fs::remove_file(part_path);
            return Err(InstallError::Network(
                "загрузка шла слишком долго → проверь скорость сети и нажми «Скачать снова»".into(),
            ));
        };
        let chunk_wait = CHUNK_TIMEOUT.min(rem);
        let chunk_res = tokio::select! {
            biased;
            _ = wait_cancelled(cancel) => {
                drop(file);
                let _ = fs::remove_file(part_path);
                return Err(InstallError::Cancelled);
            }
            r = tokio::time::timeout(chunk_wait, resp.chunk()) => r,
        };
        let chunk = match chunk_res {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                drop(file);
                let _ = fs::remove_file(part_path);
                return Err(InstallError::Network(format!(
                    "загрузка оборвалась: {} → нажми «Скачать снова»",
                    crate::net::words::reqwest_why(&e)
                )));
            }
            Err(_) => {
                drop(file);
                let _ = fs::remove_file(part_path);
                return Err(InstallError::Network(
                    "загрузка зависла (30 с без данных) → проверь сеть и нажми «Скачать снова»".into(),
                ));
            }
        };
        if expected_bytes>0 && downloaded+chunk.len() as u64>expected_bytes {
            drop(file);
            let _=fs::remove_file(part_path);
            return Err(InstallError::Checksum("файл больше указанного в каталоге → загрузка отклонена".into()));
        }
        if let Err(e) = file.write_all(&chunk) {
            drop(file);
            let _ = fs::remove_file(part_path);
            return Err(InstallError::Io(format!("ошибка записи на диск: {e} → проверь свободное место")));
        }
        hasher.update(&chunk);
        downloaded += chunk.len() as u64;
        let pct = downloaded.saturating_mul(100).checked_div(total).map(|p| p.min(100) as u8).unwrap_or(0);
        if pct != last_pct || last_emit.elapsed() >= Duration::from_millis(120) {
            last_pct = pct;
            last_emit = Instant::now();
            on_progress(InstallProgress { stage, step, steps, downloaded, total, percent: pct });
        }
    }
    file.flush().map_err(|e| InstallError::Io(format!("ошибка записи на диск: {e}")))?;
    drop(file);

    if cancel.load(Ordering::Relaxed) {
        let _ = fs::remove_file(part_path);
        return Err(InstallError::Cancelled);
    }

    on_progress(InstallProgress { stage: InstallStage::Verifying, step, steps, downloaded, total, percent: 100 });
    let got = hex_lower(&hasher.finalize());
    if !got.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(part_path);
        return Err(InstallError::Checksum(format!(
            "неверная контрольная сумма SHA-256 ({}… вместо {}…) → загрузка отклонена, нажми «Скачать снова»",
            &got[..12],
            &expected_sha256[..12.min(expected_sha256.len())]
        )));
    }
    Ok(downloaded)
}

/// Безопасно преобразует путь записи tar в относительный путь внутри папки назначения.
/// Требует обязательный корневой префикс архива (`RUNTIME_ARCHIVE_PREFIX`) — записи вне него отклоняются.
fn sanitize_tar_entry(raw: &Path) -> Result<Option<PathBuf>, InstallError> {
    let s = raw.to_string_lossy().replace('\\', "/");
    let trimmed = s.trim_start_matches("./");
    let root_dir = RUNTIME_ARCHIVE_PREFIX.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == root_dir {
        return Ok(None);
    }
    let Some(stripped) = trimmed.strip_prefix(RUNTIME_ARCHIVE_PREFIX) else {
        return Err(InstallError::Extract(format!("архив движка содержит файл вне ожидаемой папки: «{s}»")));
    };
    if stripped.is_empty() {
        return Ok(None);
    }
    let rel = Path::new(stripped);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(p) => clean.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(InstallError::Extract(format!("архив движка содержит недопустимый путь «{s}»")));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(clean))
}

/// Распаковывает проверенный `tar.gz` во временную папку, сверяет контракт и файлы, пишет манифест и переносит.
pub fn extract_runtime_archive(
    archive_path: &Path,
    archive_sha256: &str,
    staging_dir: &Path,
    target_dir: &Path,
    cancel: &AtomicBool,
) -> Result<(), InstallError> {
    let _ = fs::remove_dir_all(staging_dir);
    fs::create_dir_all(staging_dir).map_err(|e| InstallError::Io(format!("не создать папку распаковки: {e}")))?;

    let f = File::open(archive_path).map_err(|e| InstallError::Io(format!("не открыть архив движка: {e}")))?;
    let mut archive = tar::Archive::new(GzDecoder::new(f));
    let entries = archive.entries().map_err(|e| InstallError::Extract(format!("архив движка повреждён: {e}")))?;

    let mut extracted_files: Vec<String> = Vec::new();
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_dir_all(staging_dir);
            return Err(InstallError::Cancelled);
        }
        let mut entry = entry.map_err(|e| InstallError::Extract(format!("битая запись в архиве движка: {e}")))?;
        let etype = entry.header().entry_type();
        let entry_path = entry
            .path()
            .map_err(|e| InstallError::Extract(format!("некорректный путь в архиве: {e}")))?
            .into_owned();
        let Some(rel) = sanitize_tar_entry(&entry_path)? else {
            continue;
        };
        let dst = staging_dir.join(&rel);
        if etype.is_dir() {
            fs::create_dir_all(&dst).map_err(|e| InstallError::Io(format!("не создать папку в движке: {e}")))?;
        } else if etype.is_file() {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| InstallError::Io(format!("не создать папку в движке: {e}")))?;
            }
            entry.unpack(&dst).map_err(|e| InstallError::Extract(format!("не распаковать {}: {e}", rel.display())))?;
            extracted_files.push(rel.to_string_lossy().replace('\\', "/"));
        } else {
            let _ = fs::remove_dir_all(staging_dir);
            return Err(InstallError::Extract(format!(
                "архив движка содержит запрещённый тип записи ({:?})",
                etype
            )));
        }
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = fs::remove_dir_all(staging_dir);
        return Err(InstallError::Cancelled);
    }

    // Проверка контракта и обязательных файлов ДО переноса
    if let Err(e) = verify_contract(staging_dir) {
        let _ = fs::remove_dir_all(staging_dir);
        return Err(InstallError::Extract(e));
    }
    for req in CORE_RUNTIME_FILES {
        if !staging_dir.join(req).is_file() {
            let _ = fs::remove_dir_all(staging_dir);
            return Err(InstallError::Extract(format!("в архиве движка нет обязательного файла {req}")));
        }
    }

    // Записываем SHA-256 всех распакованных файлов в манифест
    let mut files = BTreeMap::new();
    for rel in extracted_files {
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_dir_all(staging_dir);
            return Err(InstallError::Cancelled);
        }
        let p = staging_dir.join(&rel);
        let size = fs::metadata(&p).map_err(|e| InstallError::Io(e.to_string()))?.len();
        let hash = sha256_file(&p).map_err(InstallError::Io)?;
        files.insert(rel, FileStamp { size, sha256: hash });
    }
    let manifest = RuntimeManifest {
        version: RUNTIME_VERSION.into(),
        header_hash: RUNTIME_HEADER_HASH.into(),
        archive_sha256: archive_sha256.to_ascii_lowercase(),
        files,
    };
    let manifest_json = serde_json::to_string_pretty(&manifest).map_err(|e| InstallError::Io(e.to_string()))?;
    fs::write(runtime_manifest_path(staging_dir), manifest_json)
        .map_err(|e| InstallError::Io(format!("не записать манифест движка: {e}")))?;

    if cancel.load(Ordering::Relaxed) {
        let _ = fs::remove_dir_all(staging_dir);
        return Err(InstallError::Cancelled);
    }

    // Переносим в рабочую папку; уникальное имя резервной папки не мешает, даже если старая DLL ещё загружена
    if let Some(parent) = target_dir.parent() {
        fs::create_dir_all(parent).map_err(|e| InstallError::Io(format!("не создать папку движка: {e}")))?;
    }
    let backup = target_dir.with_file_name(format!("runtime.old.{}", unique_tag()));
    let had_old = target_dir.exists();
    if had_old {
        if let Err(e) = fs::rename(target_dir, &backup) {
            let _ = fs::remove_dir_all(staging_dir);
            return Err(InstallError::Io(format!(
                "папка движка занята ({e}) → выгрузи модель или перезапусти Verba"
            )));
        }
    }
    if let Err(e) = fs::rename(staging_dir, target_dir) {
        if had_old {
            if let Err(rb) = fs::rename(&backup, target_dir) {
                crate::warn!("не удалось вернуть прежнюю папку движка: {rb}");
            }
        }
        let _ = fs::remove_dir_all(staging_dir);
        return Err(InstallError::Io(format!("не переместить распакованный движок: {e}")));
    }
    if had_old {
        // Если DLL уже загружена в текущий процесс, Windows вернёт ERROR_ACCESS_DENIED — подчистим при следующем запуске
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

/// Download only the pinned weights. The service supplies its own private runtime.
pub(super) async fn download_giga(
    paths: &Paths,
    sources: &InstallSources,
    proxy: Option<&InstallProxy>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(InstallProgress),
) -> Result<PathBuf, InstallError> {
    let _lock = InstallLock::acquire(&paths.local_dir())?;
    let part = paths.local_tmp_dir().join(format!("giga-{}.gguf", unique_tag()));
    let proxy = resolve_proxy_url(proxy, cancel).await?;
    let client = build_client(proxy.as_deref())?;
    download_verified(
        &client,
        DownloadTarget {
            url: &sources.model_url,
            expected_sha256: &sources.model_sha256,
            expected_bytes: sources.model_bytes,
            part_path: &part,
            stage: InstallStage::Model,
            step: 1,
            steps: 1,
        },
        cancel,
        &mut progress,
    )
    .await?;
    Ok(part)
}

/// Устанавливает недостающие или повреждённые компоненты (движок Vulkan + модель GigaAM-Dev Q8_0).
/// Возвращает `true`, если движок `transcribe.dll` был переустановлен на диске (может потребоваться перезапуск, если старая DLL уже загружена).
pub async fn install_all(
    paths: &Paths,
    sources: &InstallSources,
    proxy: Option<&InstallProxy>,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(InstallProgress),
) -> Result<bool, InstallError> {
    let _lock = InstallLock::acquire(&paths.local_dir())?;
    cleanup_stale_runtime_backups(paths);

    let runtime_dir = paths.local_runtime_dir();
    let model_file = paths.local_model_file();
    let tmp_dir = paths.local_tmp_dir();

    let need_runtime = verify_runtime(&runtime_dir, Some(&sources.runtime_sha256), true).is_err();
    let need_model = verify_model(&model_file, &sources.model_sha256, true).is_err();
    if !need_runtime && !need_model {
        return Ok(false);
    }

    let steps = u8::from(need_runtime) + u8::from(need_model);
    let mut step: u8 = 0;

    let resolved_proxy = resolve_proxy_url(proxy, &cancel).await?;
    let client = build_client(resolved_proxy.as_deref())?;
    let tag = unique_tag();
    let mut updated_runtime = false;

    if need_runtime {
        step += 1;
        let part = tmp_dir.join(format!("runtime-{tag}.tar.gz.part"));
        download_verified(
            &client,
            DownloadTarget {
                url: &sources.runtime_url,
                expected_sha256: &sources.runtime_sha256,
                expected_bytes: sources.runtime_bytes,
                part_path: &part,
                stage: InstallStage::Runtime,
                step,
                steps,
            },
            &cancel,
            &mut on_progress,
        )
        .await?;
        on_progress(InstallProgress {
            stage: InstallStage::ExtractingRuntime,
            step,
            steps,
            downloaded: sources.runtime_bytes,
            total: sources.runtime_bytes,
            percent: 100,
        });
        let staging = tmp_dir.join(format!("runtime-staging-{tag}"));
        let res = extract_runtime_archive(&part, &sources.runtime_sha256, &staging, &runtime_dir, &cancel);
        let _ = fs::remove_file(&part);
        res?;
        updated_runtime = true;
    }

    if need_model {
        step += 1;
        let part = tmp_dir.join(format!("model-{tag}.gguf.part"));
        let size = download_verified(
            &client,
            DownloadTarget {
                url: &sources.model_url,
                expected_sha256: &sources.model_sha256,
                expected_bytes: sources.model_bytes,
                part_path: &part,
                stage: InstallStage::Model,
                step,
                steps,
            },
            &cancel,
            &mut on_progress,
        )
        .await?;
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&part);
            return Err(InstallError::Cancelled);
        }
        atomic_replace_file(&part, &model_file).map_err(InstallError::Io)?;
        let manifest = ModelManifest {
            name: MODEL_NAME.into(),
            filename: MODEL_FILENAME.into(),
            sha256: sources.model_sha256.to_ascii_lowercase(),
            size,
            modified_secs: file_mtime_secs(&model_file),
            license: "MIT".into(),
        };
        let json = serde_json::to_string_pretty(&manifest).map_err(|e| InstallError::Io(e.to_string()))?;
        let _ = fs::write(model_manifest_path(&model_file), json);
    }

    let _ = fs::remove_dir(&tmp_dir);
    Ok(updated_runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Cursor;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_fake_runtime_tar_gz(extra_bad_path: Option<&str>) -> Vec<u8> {
        let enc = GzEncoder::new(Vec::new(), Compression::default());
        let mut tar = tar::Builder::new(enc);
        let contract = serde_json::json!({
            "version": RUNTIME_VERSION,
            "header_hash": RUNTIME_HEADER_HASH,
            "backends": ["vulkan", "cpu"],
            "lane": "cpu-vulkan"
        })
        .to_string();
        let files: Vec<(&str, &[u8])> = vec![
            ("transcribe-native-windows-x86_64-cpu-vulkan/contract.json", contract.as_bytes()),
            ("transcribe-native-windows-x86_64-cpu-vulkan/transcribe.dll", b"fake-transcribe"),
            ("transcribe-native-windows-x86_64-cpu-vulkan/ggml.dll", b"fake-ggml"),
            ("transcribe-native-windows-x86_64-cpu-vulkan/ggml-base.dll", b"fake-base"),
            ("transcribe-native-windows-x86_64-cpu-vulkan/ggml-vulkan.dll", b"fake-vk"),
            ("transcribe-native-windows-x86_64-cpu-vulkan/licenses/LICENSE", b"MIT License"),
        ];
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, name, Cursor::new(data)).unwrap();
        }
        if let Some(bad) = extra_bad_path {
            let mut h = tar::Header::new_gnu();
            let data = b"evil";
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            // вручную задаём путь, чтобы обойти проверку Builder
            h.as_gnu_mut().unwrap().name[..bad.len()].copy_from_slice(bad.as_bytes());
            h.set_cksum();
            tar.append(&h, Cursor::new(data)).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn sha256_bytes(b: &[u8]) -> String {
        hex_lower(&Sha256::digest(b))
    }

    fn temp_paths(tag: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!("verba-inst-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Paths { config_dir: dir.clone(), data_dir: dir }
    }

    async fn serve_map(routes: Vec<(&'static str, Vec<u8>, bool)>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        let h = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                    if let Some((_, body, drop_mid)) = routes.iter().find(|(p, _, _)| *p == path) {
                        if *drop_mid {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(&body[..body.len() / 2]).await;
                            let _ = sock.shutdown().await;
                        } else {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        }
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
                    }
                });
            }
        });
        (format!("http://{addr}"), h)
    }

    #[tokio::test]
    async fn installs_runtime_and_model_and_verifies_integrity() {
        let rt_bytes = make_fake_runtime_tar_gz(None);
        let model_bytes = vec![0x42u8; 64 * 1024];
        let rt_sha = sha256_bytes(&rt_bytes);
        let model_sha = sha256_bytes(&model_bytes);
        let (base, srv) = serve_map(vec![("/rt.tar.gz", rt_bytes.clone(), false), ("/model.gguf", model_bytes.clone(), false)]).await;
        let paths = temp_paths("ok");
        let sources = InstallSources {
            runtime_url: format!("{base}/rt.tar.gz"),
            runtime_sha256: rt_sha.clone(),
            runtime_bytes: rt_bytes.len() as u64,
            model_url: format!("{base}/model.gguf"),
            model_sha256: model_sha.clone(),
            model_bytes: model_bytes.len() as u64,
        };
        let mut stages = Vec::new();
        install_all(&paths, &sources, None, Arc::new(AtomicBool::new(false)), |p| stages.push(p.stage))
            .await
            .unwrap();
        assert!(stages.contains(&InstallStage::Runtime));
        assert!(stages.contains(&InstallStage::Model));
        verify_runtime(&paths.local_runtime_dir(), Some(&rt_sha), true).unwrap();
        verify_model(&paths.local_model_file(), &model_sha, true).unwrap();
        assert!(paths.local_runtime_dir().join("licenses/LICENSE").is_file());
        srv.abort();
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[tokio::test]
    async fn rejects_bad_checksum_without_installing() {
        let rt_bytes = make_fake_runtime_tar_gz(None);
        let model_bytes = b"corrupted-payload".to_vec();
        let rt_sha = sha256_bytes(&rt_bytes);
        let (base, srv) = serve_map(vec![("/rt.tar.gz", rt_bytes.clone(), false), ("/model.gguf", model_bytes, false)]).await;
        let paths = temp_paths("badsha");
        let sources = InstallSources {
            runtime_url: format!("{base}/rt.tar.gz"),
            runtime_sha256: rt_sha,
            runtime_bytes: rt_bytes.len() as u64,
            model_url: format!("{base}/model.gguf"),
            model_sha256: "0".repeat(64),
            model_bytes: 17,
        };
        let err = install_all(&paths, &sources, None, Arc::new(AtomicBool::new(false)), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, InstallError::Checksum(_)), "{err:?}");
        assert!(!paths.local_model_file().exists(), "битый файл не попал в рабочую папку");
        srv.abort();
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[tokio::test]
    async fn handles_mid_stream_drop_cleanly() {
        let rt_bytes = make_fake_runtime_tar_gz(None);
        let rt_sha = sha256_bytes(&rt_bytes);
        let (base, srv) = serve_map(vec![("/rt.tar.gz", rt_bytes.clone(), true)]).await;
        let paths = temp_paths("drop");
        let sources = InstallSources {
            runtime_url: format!("{base}/rt.tar.gz"),
            runtime_sha256: rt_sha,
            runtime_bytes: rt_bytes.len() as u64,
            model_url: format!("{base}/model.gguf"),
            model_sha256: "0".repeat(64),
            model_bytes: 100,
        };
        let err = install_all(&paths, &sources, None, Arc::new(AtomicBool::new(false)), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, InstallError::Network(_)), "{err:?}");
        assert!(!paths.local_runtime_dir().exists(), "обрыв не оставил полуустановленный движок");
        srv.abort();
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[tokio::test]
    async fn cancels_cleanly_and_cleans_part_files() {
        let cancel = Arc::new(AtomicBool::new(true));
        let paths = temp_paths("cancel");
        let sources = InstallSources {
            runtime_url: "http://127.0.0.1:9/rt.tar.gz".into(),
            runtime_sha256: "0".repeat(64),
            runtime_bytes: 10,
            model_url: "http://127.0.0.1:9/model.gguf".into(),
            model_sha256: "0".repeat(64),
            model_bytes: 10,
        };
        let err = install_all(&paths, &sources, None, cancel, |_| {}).await.unwrap_err();
        assert_eq!(err, InstallError::Cancelled);
        assert!(!paths.local_runtime_dir().exists());
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn rejects_path_traversal_and_unexpected_prefix_in_archive() {
        let cancel = AtomicBool::new(false);
        for bad_path in ["../escape.dll", "other-root/evil.dll"] {
            let paths = temp_paths("slip");
            fs::create_dir_all(paths.local_tmp_dir()).unwrap();
            let bad_tar = make_fake_runtime_tar_gz(Some(bad_path));
            let archive = paths.local_tmp_dir().join("bad.tar.gz");
            fs::write(&archive, &bad_tar).unwrap();
            let err = extract_runtime_archive(
                &archive,
                &sha256_bytes(&bad_tar),
                &paths.local_tmp_dir().join("staging"),
                &paths.local_runtime_dir(),
                &cancel,
            )
            .unwrap_err();
            assert!(matches!(err, InstallError::Extract(_)), "{bad_path}: {err:?}");
            assert!(!paths.local_runtime_dir().exists());
            let _ = fs::remove_dir_all(&paths.data_dir);
        }
    }

    #[tokio::test]
    async fn cancels_promptly_while_waiting_for_http_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Сервер принимает TCP и намеренно молчит, не отдавая заголовки
        let srv = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
        let paths = temp_paths("hang_cancel");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            cancel_trigger.store(true, Ordering::Relaxed);
        });
        let sources = InstallSources {
            runtime_url: format!("http://{addr}/rt.tar.gz"),
            runtime_sha256: "0".repeat(64),
            runtime_bytes: 100,
            model_url: format!("http://{addr}/model.gguf"),
            model_sha256: "0".repeat(64),
            model_bytes: 100,
        };
        let started = Instant::now();
        let err = install_all(&paths, &sources, None, cancel, |_| {}).await.unwrap_err();
        assert_eq!(err, InstallError::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(2), "отмена ждала слишком долго: {:?}", started.elapsed());
        srv.abort();
        let _ = fs::remove_dir_all(&paths.data_dir);
    }
}
