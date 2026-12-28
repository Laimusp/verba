//! Поток локального распознавания (`verba-local`) и отдельный поток установки (`verba-install`).
//!
//! - Поток контроллера и UI никогда не ждут GPU, диск или загрузку весов.
//! - Все операции с моделью (загрузка, распознавание, проверка, выгрузка) идут строго по очереди
//!   на одном потоке: `transcribe.cpp` 0.x допускает один compute-вызов на модель за раз,
//!   а `Unload` в очереди гарантированно освободит ресурсы сразу ПОСЛЕ текущей операции.
//! - Установка идёт в своём потоке с мгновенной отменой через `AtomicBool`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender};

use super::ffi::{wav_to_pcm16k_f32, LoadedSession, RunError, TranscribeLib, VulkanDevice};
use super::install::{cleanup_stale_runtime_backups, install_all, InstallError, InstallProgress, InstallProxy, InstallStage};
use super::spec::{install_status, verify_model, verify_runtime, InstallSources};
use crate::config::Paths;
use crate::{info, warn};

/// Видеокарта Vulkan для UI и выбора в настройках.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub discrete: bool,
    pub memory_total_mb: u64,
}

impl GpuInfo {
    pub fn from_vk(v: &VulkanDevice) -> Self {
        Self {
            id: v.id.clone(),
            name: v.name.clone(),
            description: v.description.clone(),
            discrete: v.discrete,
            memory_total_mb: v.memory_total / (1024 * 1024),
        }
    }

    pub fn display_label(&self) -> String {
        if self.memory_total_mb >= 1024 {
            let gb = self.memory_total_mb as f64 / 1024.0;
            format!("{} ({:.0} ГБ)", self.description, gb)
        } else if self.memory_total_mb > 0 {
            format!("{} ({} МБ)", self.description, self.memory_total_mb)
        } else {
            self.description.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InstallState {
    #[default]
    Idle,
    Working {
        stage: InstallStage,
        step: u8,
        steps: u8,
        percent: u8,
        downloaded: u64,
        total: u64,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RuntimeState {
    #[default]
    NotInstalled,
    Unloaded,
    Loading {
        device_name: String,
    },
    Loaded {
        device_id: String,
        device_name: String,
        vram_used_mb: Option<u64>,
        load_ms: u64,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LocalSnapshot {
    pub installed_runtime: bool,
    pub installed_model: bool,
    pub install: InstallState,
    pub runtime: RuntimeState,
    pub devices: Vec<GpuInfo>,
    /// ошибка загрузки `transcribe.dll` (например, нет VC++ Redistributable), чтобы не путать с «нет GPU»
    pub load_error: Option<String>,
    /// движок обновлён на диске, пока старая DLL уже загружена в процесс
    pub restart_needed: bool,
}

impl LocalSnapshot {
    pub fn installed(&self) -> bool {
        self.installed_runtime && self.installed_model
    }
    pub fn loaded(&self) -> bool {
        matches!(self.runtime, RuntimeState::Loaded { .. })
    }
    pub fn loading(&self) -> bool {
        matches!(self.runtime, RuntimeState::Loading { .. })
    }
    pub fn installing(&self) -> bool {
        matches!(self.install, InstallState::Working { .. })
    }
}

#[derive(Debug, Clone)]
pub struct LocalAnswer {
    pub text: String,
    pub device: String,
    pub load_ms: u64,
    pub run_ms: u64,
    pub mel_ms: f32,
    pub encode_ms: f32,
    pub decode_ms: f32,
}

#[derive(Debug, Clone)]
pub enum LocalFailure {
    Aborted,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct LocalCheckReport {
    pub device: String,
    pub vram_used_mb: Option<u64>,
    pub load_ms: u64,
    pub run_ms: u64,
    pub text: String,
}

/// Выбор видеокарты Vulkan строго из списка доступных: без CPU и без скрытой подмены при явном выборе.
pub fn pick_device<'a>(devices: &'a [GpuInfo], preferred: Option<&str>) -> Result<&'a GpuInfo, String> {
    if devices.is_empty() {
        return Err(
            "видеокарта с поддержкой Vulkan не найдена → локальное распознавание на CPU отключено; выбери «Онлайн» или проверь драйвер видеокарты"
                .into(),
        );
    }
    match preferred.filter(|s| !s.trim().is_empty()) {
        None => Ok(&devices[0]), // уже отсортировано: сначала дискретные, затем больше VRAM
        Some(want) => devices
            .iter()
            .find(|d| {
                d.id.eq_ignore_ascii_case(want)
                    || d.id.split('@').next().is_some_and(|uuid| uuid.eq_ignore_ascii_case(want))
                    || d.description.eq_ignore_ascii_case(want)
            })
            .ok_or_else(|| {
                format!("выбранная видеокарта ({want}) не найдена среди устройств Vulkan → выбери другую в настройках Verba")
            }),
    }
}

pub enum LocalCmd {
    /// Проверить установку на диске; при `discover_devices` загрузить DLL и просканировать карты Vulkan.
    Probe { discover_devices: bool },
    /// Скачать и проверить движок + модель.
    Install { sources: InstallSources, proxy: Option<InstallProxy> },
    /// Отменить идущую загрузку.
    CancelInstall,
    /// Загрузить (прогреть) модель на выбранной видеокарте Vulkan.
    Load { device: Option<String> },
    /// Освободить видеопамять и сессию (выполняется сразу после текущей операции).
    Unload,
    /// Распознать запись локально.
    Transcribe {
        id: u64,
        wav: Arc<Vec<u8>>,
        device: Option<String>,
        unload_after: bool,
        abort: Arc<AtomicBool>,
    },
    /// Проверить целостность SHA-256, загрузить на GPU и выполнить контрольный прогон.
    Check { device: Option<String>, wav: Option<Arc<Vec<u8>>>, keep_loaded: bool },
    /// Внутреннее: итог потока установки (`Ok(updated_runtime)`).
    InstallFinished(Result<bool, InstallError>),
    /// Внутреннее: прогресс загрузки.
    InstallProgress(InstallProgress),
    /// Закрыть поток и освободить модель.
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum LocalEvent {
    Snapshot(LocalSnapshot),
    Transcribed {
        id: u64,
        result: Result<LocalAnswer, LocalFailure>,
        started_at: Instant,
    },
    Checked(Result<LocalCheckReport, String>),
}

#[derive(Clone)]
pub struct LocalService {
    tx: Sender<LocalCmd>,
    install_cancel: Arc<AtomicBool>,
}

impl LocalService {
    /// Заглушка для интеграционных тестов: контроллер шлёт команды в переданный канал.
    pub fn from_channel(tx: Sender<LocalCmd>) -> Self {
        Self { tx, install_cancel: Arc::new(AtomicBool::new(false)) }
    }

    pub fn spawn(paths: Paths, sources: InstallSources, events: Sender<LocalEvent>) -> std::io::Result<Self> {
        let (tx, rx) = crossbeam_channel::unbounded();
        let install_cancel = Arc::new(AtomicBool::new(false));
        let tx_clone = tx.clone();
        let cancel_clone = install_cancel.clone();
        std::thread::Builder::new().name("verba-local".into()).spawn(move || {
            run(paths, sources, rx, tx_clone, events, cancel_clone);
        })?;
        Ok(Self { tx, install_cancel })
    }

    pub fn send(&self, cmd: LocalCmd) {
        if matches!(cmd, LocalCmd::CancelInstall) {
            self.install_cancel.store(true, Ordering::Relaxed);
        }
        let _ = self.tx.send(cmd);
    }
}

fn force_no_gpu() -> bool {
    std::env::var_os("VERBA_LOCAL_NO_GPU").is_some_and(|v| v != "0" && !v.is_empty())
}

struct WorkerState {
    paths: Paths,
    sources: InstallSources,
    events: Sender<LocalEvent>,
    self_tx: Sender<LocalCmd>,
    install_cancel: Arc<AtomicBool>,
    lib: Option<Arc<TranscribeLib>>,
    vk_devices: Vec<VulkanDevice>,
    session: Option<LoadedSession>,
    last_load_ms: u64,
    snap: LocalSnapshot,
}

impl WorkerState {
    fn emit(&self) {
        let _ = self.events.send(LocalEvent::Snapshot(self.snap.clone()));
    }

    /// Перечитывает состояние файлов на диске; при `discover_devices` загружает DLL и ищет карты Vulkan.
    fn probe(&mut self, discover_devices: bool) {
        let (rt, model) = install_status(&self.paths, &self.sources);
        self.snap.installed_runtime = rt;
        self.snap.installed_model = model;
        if rt && (discover_devices || self.lib.is_some()) {
            self.refresh_devices();
        } else if !rt {
            self.vk_devices.clear();
            self.snap.devices.clear();
        }
        if !rt || !model {
            if self.session.is_none() {
                self.snap.runtime = RuntimeState::NotInstalled;
            }
        } else if self.session.is_none() && matches!(self.snap.runtime, RuntimeState::NotInstalled) {
            self.snap.runtime = RuntimeState::Unloaded;
        }
        self.emit();
    }

    fn refresh_devices(&mut self) {
        if force_no_gpu() {
            self.vk_devices.clear();
            self.snap.devices.clear();
            self.snap.load_error = None;
            return;
        }
        if self.lib.is_none() {
            match TranscribeLib::load(&self.paths.local_runtime_dir()) {
                Ok(l) => {
                    self.lib = Some(l);
                    self.snap.load_error = None;
                }
                Err(e) => {
                    warn!("локальный движок: {e}");
                    self.vk_devices.clear();
                    self.snap.devices.clear();
                    self.snap.load_error = Some(e);
                    return;
                }
            }
        }
        if let Some(lib) = &self.lib {
            self.snap.load_error = None;
            self.vk_devices = if lib.vulkan_available() { lib.vulkan_devices() } else { Vec::new() };
            self.snap.devices = self.vk_devices.iter().map(GpuInfo::from_vk).collect();
        }
    }

    fn ensure_loaded(&mut self, preferred_device: Option<&str>, full_verify: bool, warmup: bool) -> Result<u64, String> {
        if let Err(e) = verify_runtime(&self.paths.local_runtime_dir(), Some(&self.sources.runtime_sha256), full_verify) {
            self.snap.installed_runtime = false;
            self.snap.runtime = RuntimeState::Error(e.clone());
            self.emit();
            return Err(e);
        }
        if let Err(e) = verify_model(&self.paths.local_model_file(), &self.sources.model_sha256, full_verify) {
            self.snap.installed_model = false;
            self.snap.runtime = RuntimeState::Error(e.clone());
            self.emit();
            return Err(e);
        }
        self.snap.installed_runtime = true;
        self.snap.installed_model = true;

        self.refresh_devices();
        if let Some(err) = self.snap.load_error.clone() {
            self.snap.runtime = RuntimeState::Error(err.clone());
            self.emit();
            return Err(err);
        }
        let chosen_info = match pick_device(&self.snap.devices, preferred_device) {
            Ok(d) => d.clone(),
            Err(e) => {
                self.snap.runtime = RuntimeState::Error(e.clone());
                self.emit();
                return Err(e);
            }
        };

        // Уже загружена на нужную видеокарту
        if let Some(s) = &self.session {
            if s.device_id == chosen_info.id {
                return Ok(0);
            }
            // Сменили видеокарту — сначала освобождаем старую
            self.unload_inner();
        }

        let Some(lib) = self.lib.clone() else {
            let e = "движок transcribe.cpp не загружен → проверь установку в настройках".to_string();
            self.snap.runtime = RuntimeState::Error(e.clone());
            self.emit();
            return Err(e);
        };
        let vk_dev = match self.vk_devices.iter().find(|d| d.id == chosen_info.id).cloned() {
            Some(d) => d,
            None => {
                let e = format!("видеокарта {} пропала → выбери другую в настройках", chosen_info.description);
                self.snap.runtime = RuntimeState::Error(e.clone());
                self.emit();
                return Err(e);
            }
        };

        self.snap.runtime = RuntimeState::Loading { device_name: chosen_info.description.clone() };
        self.emit();

        let started = Instant::now();
        match lib.load_session(&self.paths.local_model_file(), &vk_dev) {
            Ok(mut sess) => {
                if warmup {
                    if let Err(e) = sess.warmup() {
                        drop(sess);
                        warn!("GigaAM-Dev не прошла прогрев Vulkan: {e}");
                        self.snap.runtime = RuntimeState::Error(e.clone());
                        self.emit();
                        return Err(e);
                    }
                }
                let load_ms = started.elapsed().as_millis() as u64;
                let vram = sess.vram_used_mb;
                let dev_name = sess.device_name.clone();
                let dev_id = sess.device_id.clone();
                info!(
                    "GigaAM-Dev загружена на {dev_name} за {load_ms} мс{}",
                    vram.map(|m| format!(" (~{m} МиБ видеопамяти)")).unwrap_or_default()
                );
                self.session = Some(sess);
                self.last_load_ms = load_ms;
                self.snap.runtime = RuntimeState::Loaded {
                    device_id: dev_id,
                    device_name: dev_name,
                    vram_used_mb: vram,
                    load_ms,
                };
                self.emit();
                Ok(load_ms)
            }
            Err(e) => {
                warn!("GigaAM-Dev не загрузилась: {e}");
                self.snap.runtime = RuntimeState::Error(e.clone());
                self.emit();
                Err(e)
            }
        }
    }

    fn unload_inner(&mut self) {
        if let Some(sess) = self.session.take() {
            let name = sess.device_name.clone();
            drop(sess);
            info!("GigaAM-Dev выгружена из памяти ({name})");
        }
        self.snap.runtime = if self.snap.installed() { RuntimeState::Unloaded } else { RuntimeState::NotInstalled };
        self.emit();
    }

    fn start_install(&mut self, sources: InstallSources, proxy: Option<InstallProxy>) {
        if self.snap.installing() {
            return;
        }
        self.sources = sources.clone();
        self.install_cancel.store(false, Ordering::Relaxed);
        self.snap.install = InstallState::Working {
            stage: InstallStage::Runtime,
            step: 1,
            steps: 2,
            percent: 0,
            downloaded: 0,
            total: sources.runtime_bytes,
        };
        self.emit();

        let paths = self.paths.clone();
        let tx = self.self_tx.clone();
        let cancel = self.install_cancel.clone();
        let spawn = std::thread::Builder::new().name("verba-install".into()).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(LocalCmd::InstallFinished(Err(InstallError::Io(e.to_string()))));
                    return;
                }
            };
            let res = rt.block_on(install_all(&paths, &sources, proxy.as_ref(), cancel, |p| {
                let _ = tx.send(LocalCmd::InstallProgress(p));
            }));
            let _ = tx.send(LocalCmd::InstallFinished(res));
        });
        if let Err(e) = spawn {
            self.snap.install = InstallState::Error(format!("поток установки не запустился: {e}"));
            self.emit();
        }
    }

    fn handle_transcribe(
        &mut self,
        id: u64,
        wav: Arc<Vec<u8>>,
        device: Option<String>,
        unload_after: bool,
        abort: Arc<AtomicBool>,
    ) {
        let started_at = Instant::now();
        if abort.load(Ordering::Relaxed) {
            if unload_after {
                self.unload_inner();
            }
            let _ = self.events.send(LocalEvent::Transcribed { id, result: Err(LocalFailure::Aborted), started_at });
            return;
        }
        let load_ms = match self.ensure_loaded(device.as_deref(), false, false) {
            Ok(ms) => ms,
            Err(e) => {
                if unload_after && self.session.is_some() {
                    self.unload_inner();
                }
                let _ = self.events.send(LocalEvent::Transcribed { id, result: Err(LocalFailure::Error(e)), started_at });
                return;
            }
        };
        if abort.load(Ordering::Relaxed) {
            if unload_after {
                self.unload_inner();
            }
            let _ = self.events.send(LocalEvent::Transcribed { id, result: Err(LocalFailure::Aborted), started_at });
            return;
        }
        let pcm = match wav_to_pcm16k_f32(&wav) {
            Ok(p) => p,
            Err(e) => {
                if unload_after {
                    self.unload_inner();
                }
                let _ = self.events.send(LocalEvent::Transcribed { id, result: Err(LocalFailure::Error(e)), started_at });
                return;
            }
        };
        let run_started = Instant::now();
        let run_res = match self.session.as_mut() {
            Some(s) => {
                let dev = s.device_name.clone();
                s.transcribe(&pcm, &abort).map(|o| (o, dev))
            }
            None => Err(RunError::Failed("модель не загружена".into())),
        };
        let run_ms = run_started.elapsed().as_millis() as u64;
        if matches!(run_res, Err(RunError::BackendFailed(_))) {
            // Уничтожаем испорченную Vulkan-сессию, чтобы следующий запуск создал свежую
            if let Some(sess) = self.session.take() {
                drop(sess);
            }
            if let Err(RunError::BackendFailed(msg)) = &run_res {
                self.snap.runtime = RuntimeState::Error(msg.clone());
                self.emit();
            }
        } else if unload_after {
            self.unload_inner();
        }
        let result = match run_res {
            Ok((out, device)) => Ok(LocalAnswer {
                text: out.text,
                device,
                load_ms,
                run_ms,
                mel_ms: out.timings.mel_ms,
                encode_ms: out.timings.encode_ms,
                decode_ms: out.timings.decode_ms,
            }),
            Err(RunError::Aborted) => Err(LocalFailure::Aborted),
            Err(RunError::Failed(e) | RunError::BackendFailed(e)) => Err(LocalFailure::Error(e)),
        };
        let _ = self.events.send(LocalEvent::Transcribed { id, result, started_at });
    }

    fn handle_check(&mut self, device: Option<String>, wav: Option<Arc<Vec<u8>>>, keep_loaded: bool) {
        let res = (|| -> Result<LocalCheckReport, String> {
            let load_ms = self.ensure_loaded(device.as_deref(), true, false)?;
            let pcm = match wav {
                Some(w) => wav_to_pcm16k_f32(&w)?,
                None => vec![0.0f32; 8_000], // 0,5 с тишины — проверяет реальный Vulkan-прогон
            };
            let abort = AtomicBool::new(false);
            let run_started = Instant::now();
            let run_res = match self.session.as_mut() {
                Some(s) => {
                    let dev = s.device_name.clone();
                    let vram = s.vram_used_mb;
                    s.transcribe(&pcm, &abort).map(|out| (out, dev, vram))
                }
                None => Err(RunError::Failed("модель не загружена".into())),
            };
            let (out, dev_name, vram) = match run_res {
                Ok(v) => v,
                Err(RunError::Aborted) => return Err("проверка отменена".into()),
                Err(RunError::Failed(m)) => return Err(m),
                Err(RunError::BackendFailed(m)) => {
                    if let Some(sess) = self.session.take() {
                        drop(sess);
                    }
                    self.snap.runtime = RuntimeState::Error(m.clone());
                    self.emit();
                    return Err(m);
                }
            };
            let run_ms = run_started.elapsed().as_millis() as u64;
            if !keep_loaded {
                self.unload_inner();
            }
            Ok(LocalCheckReport { device: dev_name, vram_used_mb: vram, load_ms, run_ms, text: out.text })
        })();
        let _ = self.events.send(LocalEvent::Checked(res));
    }
}

fn run(
    paths: Paths,
    sources: InstallSources,
    rx: Receiver<LocalCmd>,
    self_tx: Sender<LocalCmd>,
    events: Sender<LocalEvent>,
    install_cancel: Arc<AtomicBool>,
) {
    cleanup_stale_runtime_backups(&paths);
    let mut w = WorkerState {
        paths,
        sources,
        events,
        self_tx,
        install_cancel,
        lib: None,
        vk_devices: Vec::new(),
        session: None,
        last_load_ms: 0,
        snap: LocalSnapshot::default(),
    };
    w.probe(false);

    while let Ok(cmd) = rx.recv() {
        match cmd {
            LocalCmd::Probe { discover_devices } => w.probe(discover_devices),
            LocalCmd::Install { sources, proxy } => w.start_install(sources, proxy),
            LocalCmd::CancelInstall => {
                w.install_cancel.store(true, Ordering::Relaxed);
            }
            LocalCmd::InstallProgress(p) => {
                if w.snap.installing() {
                    w.snap.install = InstallState::Working {
                        stage: p.stage,
                        step: p.step,
                        steps: p.steps,
                        percent: p.percent,
                        downloaded: p.downloaded,
                        total: p.total,
                    };
                    w.emit();
                }
            }
            LocalCmd::InstallFinished(res) => match res {
                Ok(updated_runtime) => {
                    w.snap.install = InstallState::Idle;
                    if updated_runtime && TranscribeLib::is_loaded() {
                        w.snap.restart_needed = true;
                    }
                    w.probe(true);
                }
                Err(InstallError::Cancelled) => {
                    w.snap.install = InstallState::Idle;
                    w.probe(false);
                }
                Err(e) => {
                    w.snap.install = InstallState::Error(e.words());
                    w.probe(false);
                }
            },
            LocalCmd::Load { device } => {
                let _ = w.ensure_loaded(device.as_deref(), false, true);
            }
            LocalCmd::Unload => {
                w.unload_inner();
            }
            LocalCmd::Transcribe { id, wav, device, unload_after, abort } => {
                w.handle_transcribe(id, wav, device, unload_after, abort);
            }
            LocalCmd::Check { device, wav, keep_loaded } => {
                w.handle_check(device, wav, keep_loaded);
            }
            LocalCmd::Shutdown => {
                w.install_cancel.store(true, Ordering::Relaxed);
                w.unload_inner();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(id: &str, desc: &str, discrete: bool, mb: u64) -> GpuInfo {
        GpuInfo { id: id.into(), name: id.into(), description: desc.into(), discrete, memory_total_mb: mb }
    }

    #[test]
    fn pick_device_refuses_when_no_vulkan_gpu() {
        let err = pick_device(&[], None).unwrap_err();
        assert!(err.contains("Vulkan"), "{err}");
        assert!(err.contains("CPU отключено"), "{err}");
    }

    #[test]
    fn pick_device_prefers_discrete_and_respects_explicit() {
        // Уже отсортировано как в vulkan_devices: дискретная первая
        let list = vec![
            gpu("uuid-rtx", "NVIDIA RTX", true, 16384),
            gpu("uuid-igpu", "AMD Radeon", false, 512),
        ];
        assert_eq!(pick_device(&list, None).unwrap().id, "uuid-rtx");
        assert_eq!(pick_device(&list, Some("uuid-igpu")).unwrap().id, "uuid-igpu");
        assert_eq!(pick_device(&list, Some("AMD Radeon")).unwrap().id, "uuid-igpu");
        // Пропавшая выбранная карта — ошибка, а не скрытая подмена
        let err = pick_device(&list, Some("uuid-gone")).unwrap_err();
        assert!(err.contains("не найдена"), "{err}");
    }
}
