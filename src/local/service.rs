//! One blocking client worker per Verba instance. The controller and UI never wait for IPC.
use super::client::{install_giga, Client, Model};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender};

use super::install::{InstallError, InstallProgress, InstallProxy, InstallStage};
use super::spec::InstallSources;
use crate::config::Paths;

/// Видеокарта Vulkan для UI и выбора в настройках.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub discrete: bool,
    pub memory_total_mb: u64,
}

impl GpuInfo {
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
    Configure {
        model: Option<String>,
        language: Option<String>,
    },
    Choose {
        model: String,
        language: Option<String>,
        device: Option<String>,
    },
    /// Проверить установку на диске; при `discover_devices` загрузить DLL и просканировать карты Vulkan.
    Probe {
        discover_devices: bool,
    },
    /// Скачать и проверить движок + модель.
    Install {
        sources: InstallSources,
        proxy: Option<InstallProxy>,
    },
    /// Отменить идущую загрузку.
    CancelInstall,
    /// Загрузить (прогреть) модель на выбранной видеокарте Vulkan.
    Load {
        device: Option<String>,
    },
    /// Освободить видеопамять и сессию (выполняется сразу после текущей операции).
    Unload,
    Disconnect,
    /// Распознать запись локально.
    Transcribe {
        id: u64,
        wav: Arc<Vec<u8>>,
        local: crate::config::LocalConfig,
        unload_after: bool,
        abort: Arc<AtomicBool>,
    },
    /// Проверить целостность SHA-256, загрузить на GPU и выполнить контрольный прогон.
    Check {
        device: Option<String>,
        wav: Option<Arc<Vec<u8>>>,
        keep_loaded: bool,
    },
    /// Внутреннее: итог потока установки (`Ok(updated_runtime)`).
    InstallFinished(Result<bool, InstallError>),
    /// Внутреннее: прогресс загрузки.
    InstallProgress(InstallProgress),
    /// Закрыть поток и освободить модель.
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum LocalEvent {
    Catalog(Vec<Model>),
    Shared(bool),
    Chosen { model: String, language: Option<String>, device: Option<String>, result: Result<(), String> },
    Snapshot(LocalSnapshot),
    Transcribed { id: u64, result: Result<LocalAnswer, LocalFailure>, started_at: Instant },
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

    pub fn spawn(paths: Paths, _sources: InstallSources, events: Sender<LocalEvent>) -> std::io::Result<Self> {
        let (tx, rx) = crossbeam_channel::unbounded();
        let install_cancel = Arc::new(AtomicBool::new(false));
        let client = Client::new(&paths)?;
        let tx_clone = tx.clone();
        let cancel_clone = install_cancel.clone();
        std::thread::Builder::new().name("verba-local".into()).spawn(move || {
            run(paths, client, rx, tx_clone, events, cancel_clone);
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

struct WorkerState {
    paths: Paths,
    client: Client,
    held: bool,
    device: Option<String>,
    events: Sender<LocalEvent>,
    self_tx: Sender<LocalCmd>,
    install_cancel: Arc<AtomicBool>,
    snap: LocalSnapshot,
}

impl WorkerState {
    fn emit(&self) {
        let _ = self.events.send(LocalEvent::Snapshot(self.snap.clone()));
    }

    fn probe(&mut self, discover: bool) {
        if discover {
            let result = (|| -> Result<(), String> {
                let models = self.client.models(&self.paths)?;
                self.snap.installed_model = models.iter().any(|m| m.id == self.client.model);
                let _ = self.events.send(LocalEvent::Catalog(models));
                self.snap.devices =
                    serde_json::from_value(self.client.call(json!({"op":"devices"}))?["devices"].take())
                        .map_err(|_| "не удалось прочитать список видеокарт")?;
                self.snap.installed_runtime = true;
                self.snap.load_error = None;
                if !self.held {
                    self.snap.runtime =
                        if self.snap.installed_model { RuntimeState::Unloaded } else { RuntimeState::NotInstalled };
                }
                Ok(())
            })();
            if let Err(e) = result {
                crate::warn!("локальное распознавание: {e}");
                self.snap.load_error = Some(e.clone());
                self.snap.runtime = RuntimeState::Error(e);
            }
        }
        self.emit();
    }
    fn unload_inner(&mut self) {
        self.client.release();
        self.held = false;
        self.snap.runtime = if self.snap.installed() { RuntimeState::Unloaded } else { RuntimeState::NotInstalled };
        let _ = self.events.send(LocalEvent::Shared(false));
        self.emit();
    }
    fn update_status(&mut self) {
        match self.client.call(json!({"op":"status","device":self.device})) {
            Ok(v) => {
                let _ = self.events.send(LocalEvent::Shared(v["shared"] == true));
                if v["loaded"] == false && self.snap.loaded() {
                    self.snap.runtime = RuntimeState::Unloaded;
                    self.emit();
                } else if v["loaded"] == true && !self.snap.loaded() {
                    self.mark_loaded(&v);
                }
            }
            Err(e) => {
                self.held = false;
                self.snap.runtime = RuntimeState::Error(e);
                self.emit();
            }
        }
    }
    fn mark_loaded(&mut self, v: &Value) {
        self.snap.installed_runtime = true;
        self.snap.installed_model = true;
        self.snap.load_error = None;
        let device_id = field(v, "device");
        let device_name = v["deviceName"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| self.snap.devices.iter().find(|d| d.id == device_id).map(|d| d.description.clone()))
            .unwrap_or_default();
        self.snap.runtime = RuntimeState::Loaded {
            device_id,
            device_name,
            vram_used_mb: v["vramMb"].as_u64(),
            load_ms: number(v, "loadMs"),
        };
        self.emit()
    }
    fn hold(&mut self, device: Option<String>) {
        self.device = device;
        self.snap.runtime = RuntimeState::Loading { device_name: self.device.clone().unwrap_or_default() };
        self.emit();
        match self.client.call(json!({"op":"hold","device":self.device})) {
            Ok(v) => {
                self.held = true;
                if v["loaded"] == true {
                    self.mark_loaded(&v)
                } else {
                    self.snap.runtime = RuntimeState::Unloaded;
                    self.emit();
                }
                self.update_status();
            }
            Err(e) => {
                self.client.disconnect();
                self.held = false;
                self.snap.runtime = RuntimeState::Error(e);
                self.emit();
            }
        }
    }
    fn start_install(&mut self, sources: InstallSources, proxy: Option<InstallProxy>) {
        if self.snap.installing() {
            return;
        }

        self.install_cancel.store(false, Ordering::Relaxed);
        self.snap.install = InstallState::Working {
            stage: InstallStage::Model,
            step: 1,
            steps: 1,
            percent: 0,
            downloaded: 0,
            total: sources.model_bytes,
        };
        self.emit();

        let paths = self.paths.clone();
        let tx = self.self_tx.clone();
        let cancel = self.install_cancel.clone();
        let spawn = std::thread::Builder::new().name("verba-install".into()).spawn(move || {
            let res = install_giga(&paths, sources, proxy.as_ref(), cancel, |p| {
                let _ = tx.send(LocalCmd::InstallProgress(p));
            });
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
        local: crate::config::LocalConfig,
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
        let result = if !self.snap.installed()
            && !self.paths.local_model_file().exists()
            && self.snap.devices.is_empty()
            && self.snap.load_error.is_none()
        {
            Err("модель не установлена → нажми «Скачать»".to_string())
        } else {
            self.client.request(json!({"op":"transcribe","device":local.device,"model":local.model.as_deref().unwrap_or(qed_asr::GIGA),"language":local.language}), &wav, &abort)
        };
        let cancelled = abort.load(Ordering::Acquire);
        let result = if cancelled {
            Err(LocalFailure::Aborted)
        } else {
            result
                .map(|v| LocalAnswer {
                    text: field(&v, "text"),
                    device: field(&v, "deviceName"),
                    load_ms: number(&v, "loadMs"),
                    run_ms: number(&v, "runMs"),
                    mel_ms: float(&v, "melMs"),
                    encode_ms: float(&v, "encodeMs"),
                    decode_ms: float(&v, "decodeMs"),
                })
                .map_err(LocalFailure::Error)
        };
        let success = result.is_ok();
        let _ = self.events.send(LocalEvent::Transcribed { id, result, started_at });
        if unload_after || !success {
            self.unload_inner()
        } else if self.client.model == local.model.as_deref().unwrap_or(qed_asr::GIGA) {
            self.hold(local.device)
        }
    }

    fn handle_check(&mut self, device: Option<String>, wav: Option<Arc<Vec<u8>>>, keep_loaded: bool) {
        let res = if let Some(bytes) = wav {
            self.client.request(json!({"op":"transcribe","device":device}), &bytes, &AtomicBool::new(false))
        } else {
            self.client.call(json!({"op":"check","device":device}))
        };
        let success = res.is_ok();
        let _ = self.events.send(LocalEvent::Checked(res.map(|v| LocalCheckReport {
            device: field(&v, "deviceName"),
            vram_used_mb: v["vramMb"].as_u64(),
            load_ms: number(&v, "loadMs"),
            run_ms: number(&v, "runMs"),
            text: field(&v, "text"),
        })));
        if keep_loaded && success {
            self.hold(device)
        } else {
            self.unload_inner()
        }
    }
}
fn number(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or_default()
}
fn float(v: &Value, key: &str) -> f32 {
    v[key].as_f64().unwrap_or_default() as f32
}
fn field(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().into()
}

fn run(
    paths: Paths,
    client: Client,
    rx: Receiver<LocalCmd>,
    self_tx: Sender<LocalCmd>,
    events: Sender<LocalEvent>,
    install_cancel: Arc<AtomicBool>,
) {
    let mut w = WorkerState {
        paths,
        client,
        held: false,
        device: None,
        events,
        self_tx,
        install_cancel,
        snap: LocalSnapshot::default(),
    };
    w.emit();
    loop {
        let cmd = if w.held {
            match rx.recv_timeout(std::time::Duration::from_secs(3)) {
                Ok(cmd) => cmd,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    w.update_status();
                    continue;
                }
            }
        } else if let Ok(cmd) = rx.recv() {
            cmd
        } else {
            break;
        };
        match cmd {
            LocalCmd::Configure { model, language } => {
                w.client.model = model.unwrap_or_else(|| qed_asr::GIGA.into());
                w.client.language = language;
            }
            LocalCmd::Choose { model, language, device } => {
                let result =
                    w.client.call(json!({"op":"check","model":model,"language":language,"device":device})).map(|_| ());
                let _ = w.events.send(LocalEvent::Chosen { model, language, device, result });
            }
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
                Ok(_) => {
                    w.snap.install = InstallState::Idle;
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
                if !w.snap.installed() {
                    w.probe(true);
                }
                w.hold(device);
            }
            LocalCmd::Unload => {
                w.unload_inner();
            }
            LocalCmd::Disconnect => {
                w.client.disconnect();
                w.unload_inner();
            }
            LocalCmd::Transcribe { id, wav, local, unload_after, abort } => {
                w.handle_transcribe(id, wav, local, unload_after, abort);
            }
            LocalCmd::Check { device, wav, keep_loaded } => {
                w.handle_check(device, wav, keep_loaded);
            }
            LocalCmd::Shutdown => {
                w.install_cancel.store(true, Ordering::Relaxed);
                w.client.disconnect();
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
        let list = vec![gpu("uuid-rtx", "NVIDIA RTX", true, 16384), gpu("uuid-igpu", "AMD Radeon", false, 512)];
        assert_eq!(pick_device(&list, None).unwrap().id, "uuid-rtx");
        assert_eq!(pick_device(&list, Some("uuid-igpu")).unwrap().id, "uuid-igpu");
        assert_eq!(pick_device(&list, Some("AMD Radeon")).unwrap().id, "uuid-igpu");
        // Пропавшая выбранная карта — ошибка, а не скрытая подмена
        let err = pick_device(&list, Some("uuid-gone")).unwrap_err();
        assert!(err.contains("не найдена"), "{err}");
    }
}
