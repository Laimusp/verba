//! Контроллер — машина состояний диктовки в своём потоке. Связывает хук, микрофон,
//! локальный движок (GigaAM-Dev Vulkan), сеть (OpenRouter / ChatGPT), вставку и трей.
//! Сам ничего долгого не делает: всё долгое — в потоках-исполнителях, итоги приходят каналами.
//!
//! Три режима распознавания (`recognition_mode`):
//! - `Local` — GigaAM-Dev Q8_0 через transcribe.cpp 0.6.0 Vulkan; звук не покидает компьютер;
//! - `Online` — OpenRouter или ChatGPT по входу Codex;
//! - `Hybrid` — основная клавиша диктует локально, отдельная настраиваемая — разовый онлайн.
//!
//! Гарантии:
//! - Не больше одного активного движка распознавания в любой момент времени.
//! - Локальная запись при сбое никогда не отправляется в сеть автоматически — только по явному
//!   выбору пользователя («Повторить онлайн»).
//! - Отмена (Esc во время записи или распознавания), смена режима и запоздалый результат
//!   не могут вызвать повторную или двойную вставку.

mod prefs;

pub use prefs::{show_flag, Worker};

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{select, Receiver, Sender, TryRecvError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::audio::recorder::{AudioCmd, AudioEvent};
use crate::config::{self, AudioOrigin, Bindings, Config, Engine, Paths, ProxyKind, RecognitionMode};
use crate::hotkey::binding::{Binding, MOD_ALT, MOD_WIN};
use crate::hotkey::hook::{self, HookEvent, HookThread, HotkeyId, MATCHER};
use crate::hotkey::mode::{Action, ModeMachine};
use crate::humanize::humanize;
use crate::local::{
    InstallProxy, LocalAnswer, LocalCmd, LocalEvent, LocalFailure, LocalService, LocalSnapshot, RuntimeState,
};
use crate::net::codex::{self, CodexSetup};
use crate::net::service::{Job, NetCmd, NetEvent, NetService};
use crate::net::words::Service;
use crate::net::{proxy, timing_words, words, Route, Warm};
use crate::overlay::{Overlay, Position};
use crate::paste::{self, PasteReport};
use crate::secrets;
use crate::settings::{self, ViewData};
use crate::sound::{self, Cue};
use crate::target::{self, Delivered, How, Snapshot, TargetService, Why};
use crate::tray::{MenuCmd, Status, UiEvent, UiHandle};
use crate::{error, info, warn};

/// Удержание считается потерянным, если модификаторы активного сочетания отпущены дольше этого,
/// а отпускания хук так и не увидел (Win+L, окно с правами администратора).
const LOST_RELEASE_AFTER: Duration = Duration::from_millis(300);
/// Медленная диктовка — отдельной строкой лога с разбором (CLAUDE.md §6).
const SLOW: Duration = Duration::from_secs(3);
const HISTORY_IDS_CAP: usize = 64;

pub struct Channels {
    pub hook: Receiver<HookEvent>,
    pub audio: Receiver<AudioEvent>,
    pub net: Receiver<NetEvent>,
    pub local: Receiver<LocalEvent>,
    pub ui: Receiver<UiEvent>,
    pub paste: Receiver<(u64, PasteReport)>,
    pub target: Receiver<Delivered>,
    /// сочетание, пойманное хуком при захвате в окне настроек
    pub capture: Receiver<Binding>,
}

/// Куда конкретно идёт распознавание одной диктовки (фиксируется при старте или явном повторе).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveBackend {
    Local,
    Online(Engine),
}

impl ActiveBackend {
    pub fn label(self) -> &'static str {
        match self {
            ActiveBackend::Local => "На компьютере",
            ActiveBackend::Online(e) => e.label(),
        }
    }

    pub fn is_local(self) -> bool {
        matches!(self, ActiveBackend::Local)
    }
}

/// Решение о цели для `Ctrl+Alt+V` (повтор нераспознанной записи):
/// никогда не отправляет локальный или неизвестного происхождения звук в сеть без явного выбора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteLastPlan {
    Retry(ActiveBackend),
    RefuseLocalOffline,
    RefuseOnlineInLocalMode,
    RefuseUnknownOrigin,
}

pub fn plan_paste_last(origin: AudioOrigin, mode: RecognitionMode, online_engine: Engine) -> PasteLastPlan {
    match origin {
        AudioOrigin::Local => {
            if mode.uses_local() {
                PasteLastPlan::Retry(ActiveBackend::Local)
            } else {
                PasteLastPlan::RefuseLocalOffline
            }
        }
        AudioOrigin::Online => {
            if mode.uses_online() {
                PasteLastPlan::Retry(ActiveBackend::Online(online_engine))
            } else {
                PasteLastPlan::RefuseOnlineInLocalMode
            }
        }
        AudioOrigin::Unknown => PasteLastPlan::RefuseUnknownOrigin,
    }
}

/// Разрешает, какой движок запускать по нажатию хоткея.
pub fn resolve_hotkey_backend(id: HotkeyId, mode: RecognitionMode, online_engine: Engine) -> Option<(ActiveBackend, AudioOrigin)> {
    match id {
        HotkeyId::Dictate => match mode {
            RecognitionMode::Local | RecognitionMode::Hybrid => Some((ActiveBackend::Local, AudioOrigin::Local)),
            RecognitionMode::Online => Some((ActiveBackend::Online(online_engine), AudioOrigin::Online)),
        },
        HotkeyId::OnlineDictate => match mode {
            RecognitionMode::Hybrid => Some((ActiveBackend::Online(online_engine), AudioOrigin::Online)),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingMeta {
    origin: AudioOrigin,
    #[serde(default)]
    wav_sha256: String,
}

#[derive(Clone)]
struct PendingAudio {
    id: u64,
    wav: Arc<Vec<u8>>,
    origin: AudioOrigin,
    error: String,
    /// исходное поле, в котором человек начал диктовку (для явного повтора из настроек/трея)
    target: Option<Arc<Snapshot>>,
}

#[derive(Clone, Copy)]
struct RecordingState {
    id: u64,
    pressed_at: Instant,
    trigger: HotkeyId,
    binding: Binding,
    backend: ActiveBackend,
}

struct InFlight {
    id: u64,
    backend: ActiveBackend,
    local_abort: Option<Arc<AtomicBool>>,
}

struct Dictation {
    local: crate::config::LocalConfig,
    id: u64,
    /// чем распознаётся: фиксируется при нажатии хоткея или явном повторе
    backend: ActiveBackend,
    /// происхождение записи (локальная никогда не уходит онлайн сама)
    origin: AudioOrigin,
    pressed_at: Option<Instant>,
    released_at: Option<Instant>,
    /// от нажатия до первого звука, мс; из них открытие устройства — `mic_device_ms`
    mic_open_ms: Option<u64>,
    mic_device_ms: u64,
    device: String,
    /// вставлять ли результат (Esc во время распознавания, блокировка экрана — нет)
    paste: bool,
    /// повтор из настроек без исходного поля: скопировать в буфер, не слать Ctrl+V в окно Verba
    copy_only: bool,
    /// повтор сохранённой записи
    retry: bool,
    /// явный повтор через другой движок (например, локальную запись — онлайн)
    explicit_cross_retry: bool,
    total_ms: u64,
    sent_ms: u64,
    speech_ms: u64,
    encode_ms: u64,
    wav: Option<Arc<Vec<u8>>>,
    sent_at: Option<Instant>,
    warm: Option<Warm>,
    net_ms: Option<u64>,
    tries: usize,
    net_detail: String,
    /// что было со входом Codex (обновление, повторная отправка)
    login_detail: String,
    /// фазы локального прогона
    local_detail: String,
    paste_started: Option<Instant>,
    /// поле, где был курсор при нажатии (вставка в запомненное поле)
    target: Option<Arc<Snapshot>>,
    /// как доставлено в запомненное поле — для строки лога
    delivery: Option<String>,
    /// от начала доставки до Ctrl+V или вставки, мс
    delivery_ms: Option<u64>,
    /// фокус возвращали: непрочитанный буфер значит, что текст не вставлен
    restored_focus: bool,
    /// сколько знаков заменило очеловечивание (`paste.humanize`)
    humanized: usize,
}

impl Dictation {
    fn new(id: u64, backend: ActiveBackend, origin: AudioOrigin, local: crate::config::LocalConfig) -> Self {
        Self {
            local,
            id,
            backend,
            origin,
            pressed_at: None,
            released_at: None,
            mic_open_ms: None,
            mic_device_ms: 0,
            device: String::new(),
            paste: true,
            copy_only: false,
            retry: false,
            explicit_cross_retry: false,
            total_ms: 0,
            sent_ms: 0,
            speech_ms: 0,
            encode_ms: 0,
            wav: None,
            sent_at: None,
            warm: None,
            net_ms: None,
            tries: 0,
            net_detail: String::new(),
            login_detail: String::new(),
            local_detail: String::new(),
            paste_started: None,
            target: None,
            delivery: None,
            delivery_ms: None,
            restored_focus: false,
            humanized: 0,
        }
    }
}

pub struct Controller {
    paths: Paths,
    cfg: Config,
    bindings: Bindings,
    cfg_modified: Option<SystemTime>,
    /// config.json повреждён на старте: блокируем облачную диктовку до явного выбора режима или исправления файла
    cloud_locked_by_broken_config: bool,
    epoch: Instant,
    machine: ModeMachine,
    paused: bool,
    locked: bool,
    /// идущая запись (сохраняет сочетание, чтобы смена режима не оборвала отпускание клавиши)
    recording: Option<RecordingState>,
    /// промежуточная фаза между отпусканием клавиши и получением WAV (хвост записи + кодирование)
    finalizing: Option<(u64, ActiveBackend)>,
    /// единственное активное распознавание (локальное или онлайн)
    in_flight: Option<InFlight>,
    /// локальный прогон отменён Esc и доигрывает выход из нативного вызова
    local_aborting: Option<u64>,
    /// сетевой прогон отменён Esc и ждёт подтверждения завершения задачи
    net_aborting: Option<u64>,
    /// отменённые и уже завершённые id — защита от запоздалого результата и двойной вставки
    cancelled_ids: VecDeque<u64>,
    completed_ids: VecDeque<u64>,
    dictations: HashMap<u64, Dictation>,
    pasting: HashMap<u64, Dictation>,
    /// распознано во время новой записи — вставить после неё (id, текст)
    deferred: VecDeque<(u64, String)>,
    next_id: u64,
    next_pending_id: u64,
    history: VecDeque<String>,
    /// последняя нераспознанная запись с отметкой происхождения и устойчивым id
    pending: Option<PendingAudio>,
    suppressed_while_locked: bool,
    error: Option<String>,
    has_key: bool,
    mods_released_since: Option<Instant>,
    detected_proxy: HashMap<(String, u16), ProxyKind>,
    last_cfg_check: Instant,
    /// состояние локального движка
    local_snap: LocalSnapshot,
    local_manual_unloaded: bool,
    local_idle_unloaded: bool,
    local_auto_load_sent: bool,
    local_unload_pending: bool,
    last_local_used: Option<Instant>,
    ui: UiHandle,
    net: NetService,
    local: LocalService,
    audio: Sender<AudioCmd>,
    hook: HookThread,
    paste_tx: Sender<(u64, PasteReport)>,
    /// перехват вставки в тестах (чтобы не трогать буфер обмена и ввод Windows)
    paste_override: Option<Arc<dyn Fn(u64, String) + Send + Sync>>,
    targets: Option<TargetService>,
    overlay: Plate,
    /// канал событий UI: им же возвращаются итоги фоновой работы (`Worker`)
    ui_tx: Sender<UiEvent>,
    /// состояние окна настроек
    prefs: prefs::Prefs,
    /// последнее, что ушло окну настроек: одинаковое не шлём
    shown_view: RefCell<Option<ViewData>>,
}

/// Плашка записи; оверлей не запустился — все вызовы ничего не делают.
struct Plate(Option<Overlay>);

impl Plate {
    fn set_position(&self, p: Position) {
        if let Some(o) = &self.0 {
            o.set_position(p);
        }
    }
    fn recording(&self, badge: Option<&str>) {
        if let Some(o) = &self.0 {
            match badge {
                Some(b) => o.recording_badge(b),
                None => o.recording(),
            }
        }
    }
    fn transcribing(&self, badge: Option<&str>) {
        if let Some(o) = &self.0 {
            match badge {
                Some(b) => o.transcribing_badge(b),
                None => o.transcribing(),
            }
        }
    }
    fn error(&self, text: &str) {
        if let Some(o) = &self.0 {
            o.error(text);
        }
    }
    fn flash(&self, text: &str) {
        if let Some(o) = &self.0 {
            o.flash(text);
        }
    }
    fn hide(&self) {
        if let Some(o) = &self.0 {
            o.hide();
        }
    }
    fn works(&self) -> bool {
        self.0.is_some()
    }
}

fn sec(ms: u64) -> String {
    format!("{:.2} с", ms as f64 / 1000.0).replace('.', ",")
}

fn ms_between(a: Instant, b: Instant) -> u64 {
    b.saturating_duration_since(a).as_millis() as u64
}

fn push_capped(q: &mut VecDeque<u64>, id: u64) {
    if !q.contains(&id) {
        q.push_back(id);
        while q.len() > HISTORY_IDS_CAP {
            q.pop_front();
        }
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn load_pending_from_disk(paths: &Paths, id: u64) -> Option<PendingAudio> {
    let wav = std::fs::read(paths.pending_file()).ok().filter(|w| w.len() > 44)?;
    let actual_sha = sha256_hex(&wav);
    let origin = std::fs::read_to_string(paths.pending_meta_file())
        .ok()
        .and_then(|s| serde_json::from_str::<PendingMeta>(&s).ok())
        .filter(|m| !m.wav_sha256.is_empty() && m.wav_sha256.eq_ignore_ascii_case(&actual_sha))
        .map(|m| m.origin)
        // При отсутствии, повреждении или несовпадении SHA-256 происхождение неизвестно — неявно в сеть не уйдёт никогда
        .unwrap_or(AudioOrigin::Unknown);
    Some(PendingAudio {
        id,
        wav: Arc::new(wav),
        origin,
        error: "Нераспознанная запись с прошлого запуска".into(),
        target: None,
    })
}

pub struct Parts {
    pub paths: Paths,
    pub cfg: Config,
    pub bindings: Bindings,
    pub cfg_modified: Option<SystemTime>,
    /// true, если существующий config.json не удалось прочитать/разобрать при запуске
    pub config_broken: bool,
    pub ui: UiHandle,
    pub net: NetService,
    pub local: LocalService,
    pub audio: Sender<AudioCmd>,
    pub hook: HookThread,
    pub paste_tx: Sender<(u64, PasteReport)>,
    /// None в приложении; Some в интеграционных тестах (без реального буфера и Ctrl+V)
    pub paste_override: Option<Arc<dyn Fn(u64, String) + Send + Sync>>,
    pub targets: Option<TargetService>,
    /// None — оверлей не запустился: ошибки уходят уведомлениями трея
    pub overlay: Option<Overlay>,
    pub ui_tx: Sender<UiEvent>,
    pub epoch: Instant,
}

impl Controller {
    pub fn new(p: Parts) -> Self {
        let machine = ModeMachine::new(p.cfg.hotkeys.mode, p.cfg.hotkeys.hybrid_hold_ms);
        let pending = load_pending_from_disk(&p.paths, 1);
        let next_pending_id = if pending.is_some() { 2 } else { 1 };
        let mut c = Controller {
            paths: p.paths,
            cfg: p.cfg,
            bindings: p.bindings,
            cfg_modified: p.cfg_modified,
            cloud_locked_by_broken_config: p.config_broken,
            epoch: p.epoch,
            machine,
            paused: false,
            locked: false,
            recording: None,
            finalizing: None,
            in_flight: None,
            local_aborting: None,
            net_aborting: None,
            cancelled_ids: VecDeque::new(),
            completed_ids: VecDeque::new(),
            dictations: HashMap::new(),
            pasting: HashMap::new(),
            deferred: VecDeque::new(),
            next_id: 1,
            next_pending_id,
            history: VecDeque::new(),
            pending,
            suppressed_while_locked: false,
            error: None,
            has_key: secrets::read(secrets::OPENROUTER_KEY).is_some(),
            mods_released_since: None,
            detected_proxy: HashMap::new(),
            last_cfg_check: Instant::now(),
            local_snap: LocalSnapshot::default(),
            local_manual_unloaded: false,
            local_idle_unloaded: false,
            local_auto_load_sent: false,
            local_unload_pending: false,
            last_local_used: None,
            ui: p.ui,
            net: p.net,
            local: p.local,
            audio: p.audio,
            hook: p.hook,
            paste_tx: p.paste_tx,
            paste_override: p.paste_override,
            targets: p.targets,
            overlay: Plate(p.overlay),
            ui_tx: p.ui_tx,
            prefs: prefs::Prefs::default(),
            shown_view: RefCell::new(None),
        };
        c.overlay.set_position(c.cfg.overlay);
        c.prefs.key_mask = secrets::read(secrets::OPENROUTER_KEY).map(|k| settings::mask_key(&k));
        if c.pending.is_some() {
            info!("есть нераспознанная запись с прошлого раза");
        }
        if !c.cloud_locked_by_broken_config
            && c.cfg.recognition_mode == RecognitionMode::Online
            && c.cfg.engine == Engine::OpenRouter
            && !c.has_key
        {
            c.ui.notify(words::no_key());
        }
        c.apply_route();
        c.local.send(LocalCmd::Configure{model:c.cfg.local.model.clone(),language:c.cfg.local.language.clone()});
        if c.cfg.recognition_mode.uses_local() {
            // Прогрев и сканирование карт — вне UI-потока
            c.local.send(LocalCmd::Probe { discover_devices: true });
        }
        c.publish();
        c
    }

    /// Сначала забираем все уже пришедшие хоткеи, чтобы Esc всегда побеждал готовый ответ распознавания.
    /// Возвращает `false`, если канал хука закрылся.
    fn drain_hook(&mut self, hook: &Receiver<HookEvent>) -> bool {
        loop {
            match hook.try_recv() {
                Ok(e) => self.on_hotkey(e),
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => return false,
            }
        }
    }

    pub fn run(mut self, ch: Channels) {
        loop {
            if !self.drain_hook(&ch.hook) {
                return;
            }
            let wait = if self.recording.is_some() { Duration::from_millis(100) } else { Duration::from_secs(3) };
            select! {
                recv(ch.hook) -> m => match m {
                    Ok(e) => self.on_hotkey(e),
                    Err(_) => return,
                },
                recv(ch.audio) -> m => if let Ok(e) = m {
                    if !self.drain_hook(&ch.hook) { return; }
                    self.on_audio(e);
                },
                recv(ch.net) -> m => if let Ok(e) = m {
                    if !self.drain_hook(&ch.hook) { return; }
                    self.on_net(e);
                },
                recv(ch.local) -> m => if let Ok(e) = m {
                    if !self.drain_hook(&ch.hook) { return; }
                    self.on_local(e);
                },
                recv(ch.ui) -> m => match m {
                    Ok(UiEvent::Menu(MenuCmd::Exit)) | Ok(UiEvent::Settings(settings::Cmd::Exit)) | Err(_) => {
                        self.shutdown();
                        return;
                    }
                    Ok(e) => self.on_ui(e),
                },
                recv(ch.paste) -> m => if let Ok((id, r)) = m { self.on_paste(id, r) },
                recv(ch.target) -> m => if let Ok(d) = m { self.on_target(d) },
                recv(ch.capture) -> m => if let Ok(b) = m { self.on_captured(b) },
                default(wait) => {}
            }
            self.tick();
        }
    }

    fn shutdown(&mut self) {
        if let Some(rec) = self.recording.take() {
            let _ = self.audio.send(AudioCmd::Cancel { id: rec.id });
        }
        if let Some((id, _)) = self.finalizing.take() {
            let _ = self.audio.send(AudioCmd::Cancel { id });
        }
        if let Some(job) = self.in_flight.take() {
            if let Some(abort) = job.local_abort {
                abort.store(true, Ordering::Relaxed);
            } else {
                self.net.send(NetCmd::Cancel { id: job.id });
            }
        }
        self.local.send(LocalCmd::Shutdown);
        MATCHER.set_active_op(0);
        hook::set_capturing(false);
        self.overlay.hide();
        info!("Verba закрыта");
        self.ui.quit();
    }

    fn now_ms(&self, at: Instant) -> u64 {
        ms_between(self.epoch, at)
    }

    fn sync_matcher_bindings(&self) {
        let keep_online = self
            .recording
            .as_ref()
            .filter(|r| r.trigger == HotkeyId::OnlineDictate)
            .map(|r| r.binding);
        let online_active = self.cfg.recognition_mode == RecognitionMode::Hybrid || keep_online.is_some();
        MATCHER.set_bindings_preserving(&self.bindings, online_active, keep_online);
    }

    fn update_cancel_armed(&self) {
        let active_id = self
            .recording
            .map(|r| r.id)
            .or_else(|| self.finalizing.map(|(id, _)| id))
            .or_else(|| self.in_flight.as_ref().map(|j| j.id))
            .unwrap_or(0);
        MATCHER.set_active_op(active_id);
    }

    fn is_cancelled(&self, id: u64) -> bool {
        self.cancelled_ids.contains(&id) || MATCHER.is_op_cancelled(id)
    }

    fn is_busy_recognizing(&self) -> bool {
        self.finalizing.is_some()
            || self.in_flight.is_some()
            || self.local_aborting.is_some()
            || self.net_aborting.is_some()
    }

    fn local_busy(&self) -> bool {
        self.recording.is_some_and(|r| r.backend.is_local())
            || self.finalizing.is_some_and(|(_, b)| b.is_local())
            || self.in_flight.as_ref().is_some_and(|j| j.backend.is_local())
            || self.local_aborting.is_some()
            || self.prefs.local_check_line.is_busy()
    }

    /// Единая точка согласования состояния локальной модели: при выключенном «Держать в памяти»
    /// или выходе из локального режима модель выгружается после любого завершения, отмены или сбоя.
    fn reconcile_local_model(&mut self) {
        if self.local_busy() {
            return;
        }
        let should_unload = !self.cfg.recognition_mode.uses_local() || !self.cfg.local.keep_loaded;
        if should_unload && (self.local_snap.loaded() || self.local_snap.loading()) && !self.local_unload_pending {
            self.local_unload_pending = true;
            self.local.send(LocalCmd::Unload);
        }
    }

    /// Короткая пометка для плашки записи: в «Гибриде» выделяет разовую онлайн-диктовку.
    fn overlay_badge_for(&self, backend: ActiveBackend) -> Option<&'static str> {
        if self.cfg.recognition_mode == RecognitionMode::Hybrid && !backend.is_local() {
            Some("Онлайн")
        } else {
            None
        }
    }

    /// Фактический движок текущей диктовки для шапки и подсказки трея.
    fn active_engine_label(&self) -> Option<String> {
        let backend = self
            .recording
            .map(|r| r.backend)
            .or_else(|| self.finalizing.map(|(_, b)| b))
            .or_else(|| self.in_flight.as_ref().map(|j| j.backend))?;
        Some(backend.label().to_string())
    }

    // ---------- хоткеи ----------

    fn binding(&self, id: HotkeyId) -> Option<Binding> {
        match id {
            HotkeyId::Dictate => Some(self.bindings.dictate),
            HotkeyId::OnlineDictate => self.bindings.online_dictate,
            HotkeyId::Cancel => Some(self.bindings.cancel),
            HotkeyId::Pause => Some(self.bindings.pause),
            HotkeyId::PasteLast => Some(self.bindings.paste_last),
        }
    }

    /// Проглоченное сочетание с Alt или Win: без маски отпускание Alt откроет меню окна.
    fn mask_menu(&self, id: HotkeyId) {
        if self.binding(id).is_some_and(|b| b.mods & (MOD_ALT | MOD_WIN) != 0) {
            hook::inject_menu_mask();
        }
    }

    fn on_hotkey(&mut self, e: HookEvent) {
        let ms = self.now_ms(e.at);
        match (e.id, e.pressed) {
            (HotkeyId::Dictate | HotkeyId::OnlineDictate, true) => {
                self.mask_menu(e.id);
                if self.paused {
                    return;
                }
                // Если уже идёт запись по ДРУГОЙ клавише — игнорируем (два движка одновременно не запускаем)
                if let Some(rec) = self.recording {
                    if rec.trigger != e.id {
                        return;
                    }
                    if self.machine.press(ms) == Action::Stop {
                        self.stop();
                    }
                    return;
                }
                // Не запускать второй движок, пока предыдущее распознавание ещё в работе
                if self.is_busy_recognizing() {
                    self.overlay.flash("Идёт распознавание — Esc отменит");
                    return;
                }
                let Some((backend, _)) = resolve_hotkey_backend(e.id, self.cfg.recognition_mode, self.cfg.engine) else {
                    return;
                };
                if self.cloud_locked_by_broken_config && !backend.is_local() {
                    self.show_error_pair(
                        "config.json повреждён — выбери режим",
                        "Файл config.json повреждён → исправь файл или выбери режим в настройках Verba",
                    );
                    return;
                }
                match self.machine.press(ms) {
                    Action::Start => self.start(e.at, e.id),
                    Action::Stop => self.stop(),
                    Action::None => {}
                }
            }
            (HotkeyId::Dictate | HotkeyId::OnlineDictate, false) => {
                // Игнорируем отпускание не той клавиши, что начала запись
                if let Some(rec) = self.recording {
                    if rec.trigger != e.id {
                        return;
                    }
                }
                if self.machine.release(ms) == Action::Stop {
                    self.stop();
                }
            }
            (HotkeyId::Cancel, true) => self.cancel(),
            (HotkeyId::Pause, true) => {
                self.mask_menu(e.id);
                self.toggle_pause();
            }
            (HotkeyId::PasteLast, true) => {
                self.mask_menu(e.id);
                self.paste_last();
            }
            _ => {}
        }
    }

    fn start(&mut self, pressed_at: Instant, trigger: HotkeyId) {
        self.reload_if_changed();
        let Some((backend, origin)) = resolve_hotkey_backend(trigger, self.cfg.recognition_mode, self.cfg.engine) else {
            self.machine.reset();
            return;
        };
        if self.cloud_locked_by_broken_config && !backend.is_local() {
            self.machine.reset();
            self.show_error_pair(
                "config.json повреждён — выбери режим",
                "Файл config.json повреждён → исправь файл или выбери режим в настройках Verba",
            );
            return;
        }
        let Some(binding) = self.binding(trigger) else {
            self.machine.reset();
            return;
        };
        let id = self.next_id;
        self.next_id += 1;
        // первым — микрофон: каждая миллисекунда до его открытия — потерянный звук
        let _ = self.audio.send(AudioCmd::Start { id });
        // вторым — снимок поля: человек ещё здесь, фокус на месте
        let target = self.capture_target();
        self.recording = Some(RecordingState { id, pressed_at, trigger, binding, backend });
        self.mods_released_since = None;
        let mut d = Dictation::new(id, backend, origin, self.cfg.local.clone());
        d.pressed_at = Some(pressed_at);
        d.paste = !self.locked;
        d.target = target;
        self.dictations.insert(id, d);
        self.update_cancel_armed();

        // Прогрев выбранного движка, пока человек говорит (вне UI)
        match backend {
            ActiveBackend::Online(Engine::OpenRouter) => {
                let key = secrets::read(secrets::OPENROUTER_KEY);
                self.has_key = key.is_some();
                if key.is_some() {
                    self.net.send(NetCmd::Warm { engine: Engine::OpenRouter, key });
                }
            }
            ActiveBackend::Online(Engine::Codex) => {
                self.net.send(NetCmd::Warm { engine: Engine::Codex, key: None });
            }
            ActiveBackend::Local => {
                if self.local_snap.installed()
                    && !self.local_snap.loaded()
                    && !self.local_snap.loading()
                    && !self.local_snap.installing()
                {
                    self.local_manual_unloaded = false;
                    self.local_idle_unloaded = false;
                    self.local_unload_pending = false;
                    self.local.send(LocalCmd::Load { device: self.cfg.local.device.clone() });
                }
            }
        }
        if self.cfg.sounds.recording {
            sound::play(Cue::Start);
        }
        self.overlay.recording(self.overlay_badge_for(backend));
        self.publish();
    }

    fn stop(&mut self) {
        let Some(rec) = self.recording.take() else { return };
        self.finalizing = Some((rec.id, rec.backend));
        self.sync_matcher_bindings();
        if let Some(d) = self.dictations.get_mut(&rec.id) {
            d.released_at = Some(Instant::now());
        }
        let _ = self.audio.send(AudioCmd::Stop {
            id: rec.id,
            tail_ms: self.cfg.recording.tail_ms,
            trim_silence: self.cfg.recording.trim_silence,
        });
        if self.cfg.sounds.recording {
            sound::play(Cue::Stop);
        }
        self.overlay.transcribing(self.overlay_badge_for(rec.backend));
        self.update_cancel_armed();
        self.publish();
        self.flush_deferred();
    }

    fn cancel(&mut self) {
        if let Some(rec) = self.recording.take() {
            let _ = self.audio.send(AudioCmd::Cancel { id: rec.id });
            self.dictations.remove(&rec.id);
            push_capped(&mut self.cancelled_ids, rec.id);
            self.machine.reset();
            self.sync_matcher_bindings();
            info!("диктовка #{}: отменена (во время записи)", rec.id);
            self.update_cancel_armed();
            self.reconcile_local_model();
            self.overlay_idle();
            self.publish();
            self.flush_deferred();
            return;
        }
        if let Some((id, backend)) = self.finalizing.take() {
            let _ = self.audio.send(AudioCmd::Cancel { id });
            self.dictations.remove(&id);
            push_capped(&mut self.cancelled_ids, id);
            self.machine.reset();
            info!("диктовка #{id}: отменена (во время обработки записи {})", backend.label());
            self.update_cancel_armed();
            self.reconcile_local_model();
            self.overlay.flash("Отменено");
            self.publish();
            return;
        }
        if let Some(job) = self.in_flight.take() {
            self.dictations.remove(&job.id);
            push_capped(&mut self.cancelled_ids, job.id);
            match job.backend {
                ActiveBackend::Local => {
                    if let Some(flag) = job.local_abort {
                        flag.store(true, Ordering::Relaxed);
                    }
                    self.local_aborting = Some(job.id);
                }
                ActiveBackend::Online(_) => {
                    self.net_aborting = Some(job.id);
                    self.net.send(NetCmd::Cancel { id: job.id });
                }
            }
            info!("диктовка #{}: отменена (во время распознавания {})", job.id, job.backend.label());
            self.update_cancel_armed();
            self.overlay.flash("Отменено");
            self.publish();
        }
    }

    /// Плашка после записи: идёт распознавание — «распознаю», иначе скрыть.
    fn overlay_idle(&self) {
        if self.recording.is_some() {
            return;
        }
        if let Some((_, b)) = self.finalizing {
            self.overlay.transcribing(self.overlay_badge_for(b));
        } else if let Some(j) = &self.in_flight {
            self.overlay.transcribing(self.overlay_badge_for(j.backend));
        } else {
            self.overlay.hide();
        }
    }

    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        MATCHER.set_paused(self.paused);
        if self.paused && self.recording.is_some() {
            self.cancel();
        }
        self.overlay.flash(if self.paused { "Пауза" } else { "Слушаю" });
        if self.cfg.sounds.pause {
            sound::play(if self.paused { Cue::PauseOn } else { Cue::PauseOff });
        }
        info!("{}", if self.paused { "пауза: хоткеи диктовки уходят в приложения" } else { "пауза снята" });
        self.publish();
    }

    fn paste_last(&mut self) {
        if self.recording.is_some() || self.is_busy_recognizing() {
            self.ui.notify("Распознавание уже идёт — дождись результата или нажми Esc");
            return;
        }
        if let Some(p) = self.pending.clone() {
            match plan_paste_last(p.origin, self.cfg.recognition_mode, self.cfg.engine) {
                PasteLastPlan::Retry(backend) => {
                    self.retry_pending(Some(p.id), backend, false);
                }
                PasteLastPlan::RefuseLocalOffline => {
                    self.show_error_pair(
                        "Запись локальная — выбери повтор в трее",
                        "Запись делалась локально и не уходит в сеть сама → включи локальный режим или выбери повтор в трее",
                    );
                }
                PasteLastPlan::RefuseOnlineInLocalMode => {
                    self.show_error_pair(
                        "Запись из облака — выбери повтор в трее",
                        "Запись делалась онлайн → выбери повтор на компьютере или в облаке в трее или настройках",
                    );
                }
                PasteLastPlan::RefuseUnknownOrigin => {
                    self.show_error_pair(
                        "Выбери способ повтора в трее",
                        "Происхождение записи неизвестно — без твоего выбора в сеть не уходит; выбери повтор в трее или настройках",
                    );
                }
            }
        } else if let Some(text) = self.history.front().cloned() {
            self.paste_text(0, text, None);
        } else {
            self.ui.notify("Вставлять нечего: диктовок ещё не было");
        }
    }

    /// Повтор сохранённой нераспознанной записи через выбранный движок.
    /// `expected_id`: защита от устаревшего меню трея/окна (если запись уже сменилась — отказ).
    /// `explicit == true`: человек сам нажал повтор через конкретный движок.
    fn retry_pending(&mut self, expected_id: Option<u64>, backend: ActiveBackend, explicit: bool) {
        if self.recording.is_some() || self.is_busy_recognizing() {
            self.show_error_pair("Распознавание уже идёт — Esc отменит", "Распознавание уже идёт — дождись результата или нажми Esc");
            return;
        }
        if self.cloud_locked_by_broken_config && !backend.is_local() {
            self.show_error_pair(
                "config.json повреждён — выбери режим",
                "Файл config.json повреждён → исправь файл или выбери режим в настройках Verba",
            );
            return;
        }
        let Some(p) = self.pending.clone() else {
            self.ui.notify("Нераспознанной записи нет");
            self.publish();
            return;
        };
        if let Some(want) = expected_id {
            if want != p.id {
                warn!("устаревшая команда повтора записи #{want} отклонена (актуальная #{})", p.id);
                self.publish();
                return;
            }
        }
        // Защита от скрытой утечки локального или неизвестного звука наружу
        if matches!(p.origin, AudioOrigin::Local | AudioOrigin::Unknown) && !backend.is_local() && !explicit {
            warn!("блокирована попытка неявной отправки локальной записи онлайн");
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let cross = (p.origin == AudioOrigin::Local) != backend.is_local();
        if cross {
            info!("диктовка #{id}: явный повтор записи ({:?}) через {}", p.origin, backend.label());
        } else {
            info!("диктовка #{id}: повтор сохранённой записи ({})", backend.label());
        }
        let (target, copy_only) = if explicit {
            if let Some(orig) = p.target.clone().filter(|_| self.cfg.paste.remember_field) {
                (Some(orig), false)
            } else if self.paste_override.is_none() && hook::foreground_is_ours() {
                // Повтор нажали в окне настроек, а исходного поля нет (например, после перезапуска):
                // не шлём Ctrl+V в собственное окно Verba — положим результат в буфер и историю.
                (None, true)
            } else {
                (self.capture_target(), false)
            }
        } else {
            (self.capture_target(), false)
        };
        let mut d = Dictation::new(id, backend, p.origin, self.cfg.local.clone());
        d.paste = !self.locked;
        d.copy_only = copy_only;
        d.retry = true;
        d.explicit_cross_retry = cross;
        d.wav = Some(p.wav.clone());
        d.target = target;
        self.dictations.insert(id, d);
        self.overlay.transcribing(self.overlay_badge_for(backend));
        self.dispatch_recognition(id, p.wav);
        self.publish();
    }

    fn discard_pending(&mut self, expected_id: Option<u64>) {
        if let Some(want) = expected_id {
            if self.pending.as_ref().map(|p| p.id) != Some(want) {
                warn!("устаревшая команда удаления записи #{want} отклонена");
                self.publish();
                return;
            }
        }
        self.set_pending(None);
        self.error = None;
        info!("нераспознанная запись удалена пользователем");
        self.publish();
    }

    // ---------- микрофон ----------

    fn on_audio(&mut self, e: AudioEvent) {
        match e {
            AudioEvent::Started { id, open_ms, device } => {
                if let Some(d) = self.dictations.get_mut(&id) {
                    d.mic_open_ms = d.pressed_at.map(|p| ms_between(p, Instant::now()));
                    d.mic_device_ms = open_ms;
                    d.device = device;
                }
            }
            AudioEvent::Failed { id, words } => {
                if self.recording.is_some_and(|r| r.id == id) {
                    self.recording = None;
                    self.machine.reset();
                    self.sync_matcher_bindings();
                }
                if self.finalizing.is_some_and(|(fid, _)| fid == id) {
                    self.finalizing = None;
                }
                self.dictations.remove(&id);
                self.update_cancel_armed();
                self.reconcile_local_model();
                self.fail(id, words);
                self.flush_deferred();
            }
            AudioEvent::Finished { id, processed, encode_ms, device_lost } => {
                if self.finalizing.is_some_and(|(fid, _)| fid == id) {
                    self.finalizing = None;
                }
                if self.is_cancelled(id) {
                    self.dictations.remove(&id);
                    push_capped(&mut self.cancelled_ids, id);
                    self.update_cancel_armed();
                    self.reconcile_local_model();
                    self.overlay_idle();
                    self.publish();
                    return;
                }
                if self.is_busy_recognizing() {
                    warn!("диктовка #{id}: отклонена — уже идёт другое распознавание");
                    self.dictations.remove(&id);
                    self.update_cancel_armed();
                    self.overlay_idle();
                    self.publish();
                    return;
                }
                let Some(d) = self.dictations.get_mut(&id) else {
                    self.update_cancel_armed();
                    self.reconcile_local_model();
                    self.overlay_idle();
                    self.publish();
                    return;
                };
                d.total_ms = processed.total_ms;
                d.sent_ms = processed.sent_ms;
                d.speech_ms = processed.speech_ms;
                d.encode_ms = encode_ms;
                let origin = d.origin;
                let target = d.target.clone();
                if device_lost {
                    warn!("диктовка #{id}: микрофон отключился посреди записи — распознаю то, что записано");
                }
                if self.cfg.recording.trim_silence && processed.speech_ms == 0 {
                    let mic = match d.mic_open_ms {
                        Some(ms) => format!("; хоткей→микрофон {ms} мс (открытие {} мс, {})", d.mic_device_ms, d.device),
                        None => String::new(),
                    };
                    self.dictations.remove(&id);
                    self.update_cancel_armed();
                    self.reconcile_local_model();
                    info!("диктовка #{id}: речи нет (запись {}{mic}) — не отправлял", sec(processed.total_ms));
                    if processed.total_ms >= 1500 {
                        self.show_error_pair(
                            "Речи не слышно — проверь микрофон",
                            "Речи не слышно → проверь микрофон: выбран тот и не выключен ли звук",
                        );
                    } else {
                        self.overlay_idle();
                    }
                    self.publish();
                    return;
                }
                let wav = Arc::new(processed.wav);
                d.wav = Some(wav.clone());
                let pid = self.next_pending_id;
                self.next_pending_id += 1;
                self.set_pending(Some(PendingAudio { id: pid, wav: wav.clone(), origin, error: String::new(), target }));
                self.dispatch_recognition(id, wav);
            }
        }
    }

    fn dispatch_recognition(&mut self, id: u64, wav: Arc<Vec<u8>>) {
        if self.is_busy_recognizing() {
            warn!("диктовка #{id}: отклонена — уже идёт другое распознавание");
            self.dictations.remove(&id);
            self.overlay_idle();
            return;
        }
        let Some(backend) = self.dictations.get(&id).map(|d| d.backend) else { return };
        match backend {
            ActiveBackend::Local => {
                if !self.local_snap.installed() {
                    if let Some(d) = self.dictations.remove(&id) {
                        self.log_timing(&d, None);
                    }
                    let (short, detail) = if self.cfg.recognition_mode == RecognitionMode::Hybrid {
                        (
                            "Установи модель или повтори онлайн",
                            "Модель не установлена — скачай в настройках или повтори эту запись онлайн".to_string(),
                        )
                    } else {
                        (
                            "Установи модель в настройках",
                            "Модель не установлена — открой настройки и нажми «Скачать»".to_string(),
                        )
                    };
                    self.update_pending_error(&detail);
                    self.update_cancel_armed();
                    self.fail_short(id, short, detail);
                    return;
                }
                let abort = Arc::new(AtomicBool::new(false));
                if let Some(d) = self.dictations.get_mut(&id) {
                    d.sent_at = Some(Instant::now());
                }
                self.in_flight = Some(InFlight { id, backend, local_abort: Some(abort.clone()) });
                self.update_cancel_armed();
                let unload_after = !self.cfg.local.keep_loaded || !self.cfg.recognition_mode.uses_local();
                self.local_manual_unloaded = false;
                self.local_idle_unloaded = false;
                self.local_unload_pending = unload_after;
                let local=self.dictations[&id].local.clone();
                self.local.send(LocalCmd::Transcribe {
                    id,
                    wav,
                    local,
                    unload_after,
                    abort,
                });
            }
            ActiveBackend::Online(engine) => {
                let job = match engine {
                    Engine::OpenRouter => {
                        let Some(key) = secrets::read(secrets::OPENROUTER_KEY) else {
                            self.has_key = false;
                            if let Some(d) = self.dictations.remove(&id) {
                                self.log_timing(&d, None);
                            }
                            let msg = words::no_key();
                            self.update_pending_error(&msg);
                            self.update_cancel_armed();
                            self.fail(id, msg);
                            return;
                        };
                        Job::OpenRouter { key, model: self.cfg.openrouter.model.clone() }
                    }
                    Engine::Codex => Job::Codex,
                };
                if let Some(d) = self.dictations.get_mut(&id) {
                    d.sent_at = Some(Instant::now());
                }
                self.in_flight = Some(InFlight { id, backend, local_abort: None });
                self.update_cancel_armed();
                self.net.send(NetCmd::Transcribe { id, job, wav });
            }
        }
    }

    fn update_pending_error(&mut self, msg: &str) {
        if let Some(p) = self.pending.as_mut() {
            p.error = msg.to_string();
        }
    }

    fn set_pending(&mut self, pending: Option<PendingAudio>) {
        let wav_path = self.paths.pending_file();
        let meta_path = self.paths.pending_meta_file();
        match &pending {
            Some(p) => {
                let wav_sha256 = sha256_hex(&p.wav);
                let tmp = wav_path.with_extension("wav.tmp");
                if let Some(dir) = wav_path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                // Сначала убираем старый метафайл, чтобы обрыв между записями никогда не привязал старую метку к новому WAV
                let _ = std::fs::remove_file(&meta_path);
                if let Err(e) = std::fs::write(&tmp, p.wav.as_slice()).and_then(|_| std::fs::rename(&tmp, &wav_path)) {
                    warn!("запись не сохранена на диск ({e}) — держу в памяти");
                } else if let Ok(json) = serde_json::to_string(&PendingMeta { origin: p.origin, wav_sha256 }) {
                    let mtmp = meta_path.with_extension("json.tmp");
                    if let Err(e) = std::fs::write(&mtmp, json).and_then(|_| std::fs::rename(&mtmp, &meta_path)) {
                        warn!("метаданные записи не сохранены ({e}) — после перезапуска потребуется явный выбор повтора");
                    }
                }
            }
            None => {
                if let Err(e) = std::fs::remove_file(&meta_path) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        warn!("не удалить метаданные записи: {e}");
                    }
                }
                if let Err(e) = std::fs::remove_file(&wav_path) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        warn!("не удалить файл записи ({e}) — очищаю содержимое");
                        let _ = std::fs::write(&wav_path, []);
                    }
                }
            }
        }
        self.pending = pending;
    }

    // ---------- локальный движок ----------

    fn on_local(&mut self, e: LocalEvent) {
        match e {
            LocalEvent::Catalog(models) => {
                self.prefs.local_models = models;
                self.publish();
            }
            LocalEvent::Shared(shared) => {
                if self.prefs.shared != shared {
                    self.prefs.shared = shared;
                    self.publish();
                }
            }
            LocalEvent::Chosen { model, language, device, result } => {
                match result {
                    Ok(()) if self.cfg.local.device == device => {
                        self.prefs.local_check_line = crate::settings::Line::default();
                        let mut next = self.cfg.clone();
                        next.local.model = Some(model);
                        next.local.language = language;
                        let path = self.paths.config_file();
                        match next.validate().and_then(|b| {
                            config::save(&path, &next)
                                .map(|_| b)
                                .map_err(|_| "не удалось сохранить модель → проверь доступ к настройкам".to_string())
                        }) {
                            Ok(b) => {
                                self.cfg_modified = config::modified(&path);
                                self.adopt(next, b);
                            }
                            Err(e) => self.on_local_checked(Err(e)),
                        }
                    }
                    Ok(()) => self.prefs.local_check_line = crate::settings::Line::default(),
                    Err(e) => self.on_local_checked(Err(e)),
                }
                self.publish();
            }
            LocalEvent::Snapshot(snap) => {
                let became_loaded = snap.loaded() && !self.local_snap.loaded();
                let just_finished_install = snap.installed() && !self.local_snap.installed();
                self.local_snap = snap;
                if !self.local_snap.loaded() && !self.local_snap.loading() {
                    self.local_unload_pending = false;
                }
                if became_loaded {
                    self.last_local_used = Some(Instant::now());
                }
                if just_finished_install {
                    self.local_auto_load_sent = false;
                }
                // Если модель загрузилась, когда «Держать в памяти» выключено или локальный режим уже отключён — выгружаем сразу
                self.reconcile_local_model();

                // Автопрогрев вне UI, когда локальный режим включён и модель держим в памяти
                if self.cfg.recognition_mode.uses_local()
                    && self.local_snap.installed()
                    && !self.local_snap.loaded()
                    && !self.local_snap.loading()
                    && !self.local_snap.installing()
                    && self.local_snap.load_error.is_none()
                    && !self.local_snap.devices.is_empty()
                    && !matches!(self.local_snap.runtime, RuntimeState::Error(_))
                    && self.cfg.local.keep_loaded
                    && !self.local_manual_unloaded
                    && !self.local_idle_unloaded
                    && !self.local_auto_load_sent
                {
                    self.local_auto_load_sent = true;
                    self.local.send(LocalCmd::Load { device: self.cfg.local.device.clone() });
                }
                self.publish();
            }
            LocalEvent::Transcribed { id, result, started_at } => {
                if self.local_aborting == Some(id) {
                    self.local_aborting = None;
                }
                if self.in_flight.as_ref().is_some_and(|j| j.id == id) {
                    self.in_flight = None;
                }
                self.last_local_used = Some(Instant::now());
                self.update_cancel_armed();

                // Запоздалый или отменённый результат: никогда не вставляем
                if self.is_cancelled(id) || self.completed_ids.contains(&id) {
                    push_capped(&mut self.cancelled_ids, id);
                    self.dictations.remove(&id);
                    self.reconcile_local_model();
                    self.overlay_idle();
                    self.publish();
                    return;
                }
                let Some(mut d) = self.dictations.remove(&id) else {
                    self.reconcile_local_model();
                    self.overlay_idle();
                    self.publish();
                    return;
                };
                d.sent_at = Some(started_at);
                match result {
                    Ok(LocalAnswer { text, device, load_ms, run_ms, mel_ms, encode_ms, decode_ms }) => {
                        d.local_detail = if load_ms > 0 {
                            format!(
                                "Vulkan ({device}): загрузка {load_ms} мс, прогон {run_ms} мс (mel {mel_ms:.0}, enc {encode_ms:.0}, dec {decode_ms:.0})"
                            )
                        } else {
                            format!(
                                "Vulkan ({device}): прогон {run_ms} мс (mel {mel_ms:.0}, enc {encode_ms:.0}, dec {decode_ms:.0})"
                            )
                        };
                        if !text.is_empty() {
                            self.succeed(d, text);
                        } else {
                            self.log_timing(&d, None);
                            let detail: String = if self.cfg.recognition_mode == RecognitionMode::Hybrid {
                                "Модель не разобрала речь — скажи ещё раз или повтори онлайн".into()
                            } else {
                                "Модель не разобрала речь — скажи ещё раз".into()
                            };
                            self.update_pending_error(&detail);
                            self.fail_short(id, "Не слышу речи — скажи ещё раз", detail);
                        }
                    }
                    Err(LocalFailure::Aborted) => {
                        info!("диктовка #{id}: локальный прогон остановлен по отмене");
                        self.overlay_idle();
                    }
                    Err(LocalFailure::Error(err)) => {
                        self.log_timing(&d, None);
                        let short = if self.cfg.recognition_mode == RecognitionMode::Hybrid {
                            "Запись сохранена — повтор в трее"
                        } else {
                            "Ошибка модели — открой настройки"
                        };
                        self.update_pending_error(&err);
                        self.fail_short(id, short, err);
                    }
                }
                self.reconcile_local_model();
                self.publish();
            }
            LocalEvent::Checked(r) => {
                self.last_local_used = Some(Instant::now());
                self.on_local_checked(r);
                self.reconcile_local_model();
            }
        }
    }

    // ---------- сеть ----------

    fn on_net(&mut self, e: NetEvent) {
        match e {
            NetEvent::Warmed(w) => {
                if let Some(err) = &w.error {
                    warn!("прогрев соединения не удался: {err}");
                } else if w.replaced {
                    warn!("прогрев: первое соединение молчало — открыто новое ({})", sec(w.ms));
                }
                let target = self.recording.map(|r| r.id).or_else(|| self.dictations.keys().max().copied());
                if let Some(d) = target.and_then(|id| self.dictations.get_mut(&id)) {
                    d.warm = Some(w);
                }
            }
            NetEvent::Cancelled { id } => {
                if self.net_aborting == Some(id) {
                    self.net_aborting = None;
                }
                self.publish();
            }
            NetEvent::Transcribed { id, engine, result, sent_at, trace } => {
                if self.net_aborting == Some(id) {
                    self.net_aborting = None;
                }
                if self.in_flight.as_ref().is_some_and(|j| j.id == id) {
                    self.in_flight = None;
                }
                self.update_cancel_armed();

                // Запоздалый или отменённый результат: никогда не вставляем
                if self.is_cancelled(id) || self.completed_ids.contains(&id) {
                    push_capped(&mut self.cancelled_ids, id);
                    self.dictations.remove(&id);
                    self.overlay_idle();
                    self.publish();
                    return;
                }
                let Some(mut d) = self.dictations.remove(&id) else {
                    self.overlay_idle();
                    self.publish();
                    return;
                };
                d.sent_at = Some(sent_at);
                d.login_detail = codex::trace_words(&trace);
                match result {
                    Ok(a) => {
                        d.tries = a.attempts.len();
                        d.net_ms = Some(a.ms);
                        d.net_detail = timing_words(&a.attempts);
                        if a.status == 200 {
                            match a.text() {
                                Some(t) if !t.is_empty() => self.succeed(d, t),
                                _ => {
                                    self.log_timing(&d, None);
                                    let msg = "Модель вернула пустой текст — скажи ещё раз".to_string();
                                    self.update_pending_error(&msg);
                                    self.fail_short(id, "Не слышу речи — скажи ещё раз", msg);
                                }
                            }
                        } else {
                            self.log_timing(&d, None);
                            let msg = match engine {
                                Engine::OpenRouter => {
                                    if a.status == 401 || a.status == 403 {
                                        self.has_key = secrets::read(secrets::OPENROUTER_KEY).is_some();
                                    }
                                    words::refusal(a.status, &words::or_message(a.json.as_ref()), &self.cfg.openrouter.model)
                                }
                                Engine::Codex => codex::answer_words(&a, &trace),
                            };
                            self.update_pending_error(&msg);
                            self.fail(id, msg);
                        }
                    }
                    Err(f) => {
                        d.tries = f.attempts().len();
                        d.net_detail = timing_words(f.attempts());
                        self.log_timing(&d, None);
                        let service = match engine {
                            Engine::OpenRouter => Service::OpenRouter,
                            Engine::Codex => Service::ChatGpt,
                        };
                        let msg = f.words_at(service, self.cfg.proxy.is_some());
                        self.update_pending_error(&msg);
                        self.fail(id, msg);
                    }
                }
                self.publish();
            }
            NetEvent::KeyChecked(r) => self.on_key_checked(r),
            NetEvent::CodexChecked(r) => self.on_codex_checked(r),
            NetEvent::Models(r) => self.on_models(r),
            NetEvent::ProxyChecked { host, port, result } => self.on_proxy_checked(host, port, result),
            NetEvent::ProxyDetected { host, port, kind } => {
                let same = self.cfg.proxy.as_ref().is_some_and(|p| p.host == host && p.port == port);
                match kind {
                    Some(k) => {
                        info!("прокси {host}:{port}: вид {k:?}");
                        self.detected_proxy.insert((host.clone(), port), k);
                        if same {
                            if let Some(p) = self.cfg.proxy.as_mut() {
                                p.kind = k;
                            }
                            self.save_config();
                            self.apply_route();
                            self.ui.notify(format!("Прокси {host}:{port} работает ({k:?})"));
                        }
                    }
                    None => {
                        warn!("прокси {host}:{port}: не ответил ни как HTTP, ни как SOCKS");
                        self.ui.notify(format!("Прокси {host}:{port} не отвечает → проверь адрес, порт и логин"));
                    }
                }
            }
            NetEvent::RouteError(e) => {
                error!("{e}");
                self.ui.notify(e);
            }
        }
    }

    fn succeed(&mut self, d: Dictation, text: String) {
        // Защита от двойной вставки и гонки с Esc прямо в хуке
        if self.completed_ids.contains(&d.id) || self.is_cancelled(d.id) {
            return;
        }
        push_capped(&mut self.completed_ids, d.id);
        if self.pending.as_ref().zip(d.wav.as_ref()).is_some_and(|(p, w)| Arc::ptr_eq(&p.wav, w)) {
            self.set_pending(None);
        }
        self.error = None;
        self.history.push_front(text.clone());
        self.history.truncate(self.cfg.history_size);
        if d.copy_only {
            let (out, humanized) = self.outgoing(text);
            let mut d = d;
            d.humanized = humanized;
            let copied = paste::copy_text(&out);
            info!("диктовка #{}: распознана из настроек (без поля), скопирована={copied}", d.id);
            self.log_timing(&d, None);
            if copied {
                self.overlay.flash("Скопировано — вставь через Ctrl+V");
            } else {
                self.overlay.flash("Готово — вставь через Ctrl+Alt+V");
            }
        } else if d.paste && !self.locked {
            let id = d.id;
            let mut d = d;
            d.paste_started = Some(Instant::now());
            let target = d.target.clone();
            self.pasting.insert(id, d);
            if self.recording.is_some() && self.remember_field(&target) {
                info!("диктовка #{id}: распознана во время новой записи — вставлю после неё");
                self.deferred.push_back((id, text));
            } else {
                self.paste_text(id, text, target);
            }
        } else {
            if self.locked {
                self.suppressed_while_locked = true;
            }
            info!("диктовка #{}: распознана, не вставлена (отмена или экран заблокирован)", d.id);
            self.log_timing(&d, None);
        }
        self.overlay_idle();
        self.publish();
    }

    /// Снимок поля в фокусе, если вставка в запомненное поле включена.
    fn capture_target(&self) -> Option<Arc<Snapshot>> {
        if !self.cfg.paste.remember_field {
            return None;
        }
        self.targets.as_ref().map(|t| t.capture(&self.cfg.paste.games))
    }

    fn remember_field(&self, target: &Option<Arc<Snapshot>>) -> bool {
        target.is_some() && self.cfg.paste.remember_field
    }

    /// Вставки, отложенные на время записи.
    fn flush_deferred(&mut self) {
        if self.recording.is_some() {
            return;
        }
        while let Some((id, text)) = self.deferred.pop_front() {
            if self.locked {
                self.suppressed_while_locked = true;
                if let Some(d) = self.pasting.remove(&id) {
                    info!("диктовка #{id}: не вставлена — экран заблокирован");
                    self.log_timing(&d, None);
                }
                continue;
            }
            let target = self.pasting.get(&id).and_then(|d| d.target.clone());
            self.paste_text(id, text, target);
        }
    }

    /// Текст, каким он уходит из Verba (вставка, копия из истории трея): с очеловечиванием, если
    /// оно включено. История хранит исходник — переключатель действует и на уже распознанное.
    fn outgoing(&self, text: String) -> (String, usize) {
        if !self.cfg.paste.humanize {
            return (text, 0);
        }
        match humanize(&text) {
            (Cow::Borrowed(_), _) => (text, 0),
            (Cow::Owned(t), n) => (t, n),
        }
    }

    fn paste_text(&mut self, id: u64, text: String, target: Option<Arc<Snapshot>>) {
        let (mut text, humanized) = self.outgoing(text);
        if let Some(d) = self.pasting.get_mut(&id) {
            d.humanized = humanized;
        }
        if self.cfg.paste.trailing_space && !text.ends_with(char::is_whitespace) {
            text.push(' ');
        }
        if let Some(sink) = &self.paste_override {
            sink(id, text);
            let _ = self
                .paste_tx
                .send((id, PasteReport { chord_ms: 0, read_ms: Some(1), restored: false, aborted: false, error: None }));
            return;
        }
        let tx = self.paste_tx.clone();
        let done = move |r| {
            let _ = tx.send((id, r));
        };
        match target.filter(|_| self.cfg.paste.remember_field).zip(self.targets.as_ref()) {
            Some((snapshot, targets)) => targets.deliver(target::Job {
                id,
                text,
                snapshot,
                method: self.cfg.paste.method,
                restore_clipboard: self.cfg.paste.restore_clipboard,
                games: self.cfg.paste.games.clone(),
                done: Box::new(done),
            }),
            None => paste::paste(text, self.cfg.paste.method, self.cfg.paste.restore_clipboard, done),
        }
    }

    fn on_target(&mut self, e: Delivered) {
        let Delivered { id, how, detail, ms } = e;
        let Some(d) = self.pasting.get_mut(&id) else {
            info!("вставка #{id}: {detail}");
            return;
        };
        d.delivery = Some(detail);
        d.delivery_ms = Some(ms);
        match how {
            How::Same | How::PasteError => {}
            How::Restored { .. } => d.restored_focus = true,
            How::ReplaceSel => {
                if let Some(d) = self.pasting.remove(&id) {
                    self.log_timing(&d, None);
                }
            }
            How::NotPasted(why) => {
                if let Some(d) = self.pasting.remove(&id) {
                    self.log_timing(&d, None);
                }
                self.fail(id, why.words(&self.bindings.paste_last.label()));
            }
        }
    }

    fn on_paste(&mut self, id: u64, r: PasteReport) {
        let restored_focus = self.pasting.get(&id).is_some_and(|d| d.restored_focus);
        if let Some(d) = self.pasting.remove(&id) {
            self.log_timing(&d, Some(&r));
        }
        if r.aborted {
            return;
        }
        if let Some(e) = r.error {
            self.fail(id, e);
        } else if r.read_ms.is_none() && restored_focus {
            self.fail(id, Why::NotRead.words(&self.bindings.paste_last.label()));
        } else if r.read_ms.is_none() && self.cfg.paste.restore_clipboard {
            info!(
                "вставка #{id}: приложение не прочитало буфер за 8 с — фокус не в текстовом поле или окно запущено с правами администратора (Verba без прав в него не пишет); текст — в «Последних диктовках»"
            );
        }
    }

    fn fail(&mut self, id: u64, words: String) {
        self.fail_short(id, &words, words.clone());
    }

    /// Ошибка с коротким текстом для плашки (не обрезается на 468 px) и полным для настроек/лога.
    fn fail_short(&mut self, id: u64, short_overlay: &str, detail: String) {
        error!("диктовка #{id}: {detail}");
        self.error = Some(detail.clone());
        self.show_error_pair(short_overlay, &detail);
        if self.cfg.sounds.errors {
            sound::play(Cue::Error);
        }
        self.publish();
    }

    /// Ошибка словами: короткая строка на плашке записи (чтобы не резалось действие), иначе уведомление трея.
    fn show_error_pair(&self, short_overlay: &str, full_notify: &str) {
        if self.overlay.works() && self.cfg.overlay != Position::Off && self.recording.is_none() {
            self.overlay.error(short_overlay);
        } else {
            self.ui.notify(full_notify.to_string());
        }
    }

    /// Строка лога с фазами (CLAUDE.md §6): без текста диктовки и ключей.
    fn log_timing(&self, d: &Dictation, paste: Option<&PasteReport>) {
        let mut parts = vec![d.backend.label().to_string()];
        if let Some(ms) = d.mic_open_ms {
            let dev = if d.device.is_empty() { "?" } else { &d.device };
            parts.push(format!("хоткей→микрофон {ms} мс (открытие {} мс, {dev})", d.mic_device_ms));
        }
        if d.retry {
            parts.push(if d.explicit_cross_retry {
                "явный повтор другим движком".into()
            } else {
                "повтор сохранённой записи".into()
            });
        } else {
            parts.push(format!("запись {}, речь {}, ушло {}", sec(d.total_ms), sec(d.speech_ms), sec(d.sent_ms)));
            parts.push(format!("обработка {} мс", d.encode_ms));
        }
        if let Some(w) = &d.wav {
            parts.push(format!("{} КБ", w.len() / 1024));
        }
        if !d.local_detail.is_empty() {
            parts.push(d.local_detail.clone());
        }
        match &d.warm {
            Some(Warm { connect_ms: Some(c), .. }) => parts.push(format!("прогрев: новое соединение {}", sec(*c))),
            Some(Warm { error: Some(e), .. }) => parts.push(format!("прогрев не удался: {e}")),
            Some(_) => parts.push("прогрев: соединение живое".into()),
            None => {}
        }
        if !d.login_detail.is_empty() {
            parts.push(d.login_detail.clone());
        }
        if let Some(ms) = d.net_ms {
            parts.push(format!("сеть {} ({} отпр.)", sec(ms), d.tries.max(1)));
        }
        if let Some(t) = &d.target {
            parts.push(format!("снимок поля {} мкс", t.capture_us));
        }
        if let Some(how) = &d.delivery {
            parts.push(format!("запомненное поле: {how}"));
        }
        if d.humanized > 0 {
            parts.push(format!("очеловечено знаков: {}", d.humanized));
        }
        let from = d.released_at.or(d.sent_at);
        let mut total = None;
        if let Some(r) = paste {
            parts.push(format!(
                "вставка: Ctrl+V через {} мс, прочитано {}",
                r.chord_ms,
                r.read_ms.map(|m| format!("через {m} мс")).unwrap_or_else(|| "не было".into())
            ));
        }
        let insert_ms = match (paste, d.delivery_ms) {
            (Some(r), Some(dm)) => Some(dm + r.chord_ms),
            (Some(r), None) => Some(r.chord_ms),
            (None, Some(dm)) if d.delivery.is_some() => Some(dm),
            _ => None,
        };
        if let (Some(f), Some(ps), Some(ins)) = (from, d.paste_started, insert_ms) {
            let ms = ms_between(f, ps) + ins;
            total = Some(ms);
            let from = if d.retry { "от повторной отправки" } else { "от отпускания" };
            parts.push(format!("{from} до вставки {}", sec(ms)));
        }
        info!("диктовка #{}: {}", d.id, parts.join("; "));
        let slow = total.is_some_and(|t| t > SLOW.as_millis() as u64);
        if slow || d.tries > 1 || !d.login_detail.is_empty() {
            let what = if slow {
                "медленная"
            } else if d.tries > 1 {
                "с повтором"
            } else {
                "с обновлением входа"
            };
            let warm = match &d.warm {
                Some(w) => format!(
                    "; прогрев {} ({}{})",
                    sec(w.ms),
                    w.status.map(|s| s.to_string()).unwrap_or_else(|| "без ответа".into()),
                    if w.replaced { ", клиент заменён" } else { "" }
                ),
                None => String::new(),
            };
            let detail = if !d.net_detail.is_empty() { &d.net_detail } else { &d.local_detail };
            warn!("диктовка #{} {what}: {detail}{warm}", d.id);
        }
    }

    // ---------- трей и сессия ----------

    fn on_ui(&mut self, e: UiEvent) {
        match e {
            UiEvent::Menu(cmd) => match cmd {
                MenuCmd::TogglePause => self.toggle_pause(),
                MenuCmd::SelectRecognitionMode(mode) => self.select_recognition_mode(mode),
                MenuCmd::SelectModel(i) => {
                    // Выбор модели меняет только онлайн-настройки и никогда не переключает режим с локального на онлайн
                    if let Some(m) = self.cfg.openrouter.models.get(i).cloned() {
                        info!("онлайн-движок OpenRouter, модель: {m}");
                        self.set(|c| {
                            c.openrouter.model = m;
                            c.engine = Engine::OpenRouter;
                        });
                    }
                }
                MenuCmd::SelectEngine(engine) => self.select_engine(engine),
                MenuCmd::LocalLoad => self.local_manual_load(),
                MenuCmd::LocalUnload => self.local_manual_unload(),
                MenuCmd::RetryPendingLocal(pid) => self.retry_pending(Some(pid), ActiveBackend::Local, true),
                MenuCmd::RetryPendingOnline(pid) => {
                    self.retry_pending(Some(pid), ActiveBackend::Online(self.cfg.engine), true)
                }
                MenuCmd::DiscardPending(pid) => self.discard_pending(Some(pid)),
                MenuCmd::CopyHistory(i) => {
                    if let Some(t) = self.history.get(i).cloned() {
                        if !paste::copy_text(&self.outgoing(t).0) {
                            self.ui.notify("Буфер обмена занят другой программой → попробуй ещё раз");
                        }
                    }
                }
                MenuCmd::Exit => {}
            },
            UiEvent::Settings(cmd) => self.on_settings(cmd),
            UiEvent::Worker(w) => self.on_worker(w),
            UiEvent::Lock => {
                self.locked = true;
                if self.recording.is_some() {
                    info!("экран заблокирован во время записи — останавливаю, текст не вставлю");
                    self.machine.reset();
                    self.stop();
                }
                for d in self.dictations.values_mut() {
                    d.paste = false;
                }
            }
            UiEvent::Unlock | UiEvent::Resume => {
                if matches!(e, UiEvent::Unlock) {
                    self.locked = false;
                }
                self.hook.reinstall();
                self.machine.forget_hold();
                if self.recording.is_none() {
                    MATCHER.reset_held();
                }
                if self.suppressed_while_locked && !self.locked {
                    self.suppressed_while_locked = false;
                    self.ui.notify(format!(
                        "Пока экран был заблокирован, текст не вставлялся → «вставить последнее» ({})",
                        self.bindings.paste_last.label()
                    ));
                }
            }
        }
    }

    fn select_recognition_mode(&mut self, mode: RecognitionMode) {
        let was_broken = self.cloud_locked_by_broken_config;
        if mode == self.cfg.recognition_mode && !was_broken {
            return;
        }
        self.cloud_locked_by_broken_config = false;
        info!("режим распознавания: {} — со следующей диктовки", mode.label());
        self.set(|c| c.recognition_mode = mode);
        if mode == RecognitionMode::Online && self.cfg.engine == Engine::OpenRouter && !self.has_key && !self.prefs.open {
            self.ui.notify(words::no_key());
        } else if mode.uses_local() && !self.local_snap.installed() && !self.prefs.open {
            self.ui.notify("Для работы на компьютере скачай GigaAM-Dev в настройках Verba");
        }
    }

    fn select_engine(&mut self, engine: Engine) {
        if engine == self.cfg.engine {
            return;
        }
        info!("онлайн-движок: {} — со следующей диктовки", engine.label());
        self.set(|c| c.engine = engine);
        if engine == Engine::OpenRouter && !self.has_key && !self.prefs.open {
            self.ui.notify(words::no_key());
        }
    }

    fn local_manual_load(&mut self) {
        self.local_manual_unloaded = false;
        self.local_idle_unloaded = false;
        self.local_auto_load_sent = true;
        self.local_unload_pending = false;
        self.local.send(LocalCmd::Load { device: self.cfg.local.device.clone() });
        self.publish();
    }

    fn local_manual_unload(&mut self) {
        self.local_manual_unloaded = true;
        self.local_unload_pending = true;
        self.local.send(LocalCmd::Unload);
        self.publish();
    }

    /// Прокси для установщика локальных компонентов (с автоопределением при `ProxyKind::Auto`).
    fn install_proxy(&self) -> Option<InstallProxy> {
        let p = self.cfg.proxy.clone()?;
        let kind = match p.kind {
            ProxyKind::Auto => self.detected_proxy.get(&(p.host.clone(), p.port)).copied().unwrap_or(ProxyKind::Auto),
            k => k,
        };
        let pass = secrets::read(secrets::PROXY_PASSWORD);
        Some(InstallProxy {
            kind,
            host: p.host,
            port: p.port,
            user: p.user,
            pass,
            probe_url: self.cfg.openrouter.base_url.clone(),
        })
    }

    // ---------- настройки ----------

    /// Адрес прокси с паролем; вид не известен — запуск определения и пока HTTP.
    fn proxy_url(&mut self) -> Option<String> {
        let base_url = self.cfg.openrouter.base_url.clone();
        let p = self.cfg.proxy.clone()?;
        let pass = secrets::read(secrets::PROXY_PASSWORD);
        let kind = match p.kind {
            ProxyKind::Auto => match self.detected_proxy.get(&(p.host.clone(), p.port)) {
                Some(k) => *k,
                None => {
                    self.net.send(NetCmd::DetectProxy {
                        base_url: base_url.clone(),
                        host: p.host.clone(),
                        port: p.port,
                        user: p.user.clone(),
                        pass: pass.clone(),
                    });
                    ProxyKind::Http
                }
            },
            k => k,
        };
        Some(proxy::proxy_url(kind, &p.host, p.port, p.user.as_deref(), pass.as_deref()))
    }

    /// Маршруты обоих онлайн-движков: прокси общий.
    fn apply_route(&mut self) {
        let proxy = self.proxy_url();
        self.net.send(NetCmd::SetRoute(Route { base_url: self.cfg.openrouter.base_url.clone(), proxy: proxy.clone() }));
        self.net.send(NetCmd::SetCodex(CodexSetup {
            base_url: self.cfg.codex.base_url.clone(),
            proxy,
            auth_file: codex::auth_file(),
            program: self.cfg.codex.program.as_ref().map(std::path::PathBuf::from),
        }));
    }

    fn save_config(&mut self) {
        let path = self.paths.config_file();
        match config::save(&path, &self.cfg) {
            Ok(()) => self.cfg_modified = config::modified(&path),
            Err(e) => self.ui.notify(format!("настройки не сохранены: {e} → проверь права на {}", path.display())),
        }
    }

    /// Изменение из окна настроек или меню трея: проверить, применить сразу, записать в config.json.
    fn change(&mut self, f: impl FnOnce(&mut Config)) -> Result<(), String> {
        let mut new = self.cfg.clone();
        f(&mut new);
        let bindings = new.validate()?;
        self.adopt(new, bindings);
        self.save_config();
        Ok(())
    }

    /// `change` из меню трея: ошибка — уведомлением.
    fn set(&mut self, f: impl FnOnce(&mut Config)) {
        if let Err(e) = self.change(f) {
            warn!("{e}");
            self.ui.notify(e);
        }
    }

    /// Новые настройки — в дело без перезапуска: хоткеи, режим, микрофон, локальный движок, маршрут, плашка.
    fn adopt(&mut self, new: Config, bindings: Bindings) {
        let route_changed =
            new.proxy != self.cfg.proxy || new.openrouter.base_url != self.cfg.openrouter.base_url || new.codex != self.cfg.codex;
        let mic_changed = new.microphone != self.cfg.microphone;
        let keys_changed = new.hotkeys != self.cfg.hotkeys;
        let old_mode = self.cfg.recognition_mode;
        let old_local = self.cfg.local.clone();

        if keys_changed && self.recording.is_some() {
            self.cancel();
        }
        let overlay = new.overlay;
        self.cfg = new;
        self.bindings = bindings;
        self.sync_matcher_bindings();
        self.machine.configure(self.cfg.hotkeys.mode, self.cfg.hotkeys.hybrid_hold_ms);

        if mic_changed {
            let _ = self.audio.send(AudioCmd::Configure(self.cfg.microphone.clone()));
        }
        if route_changed {
            self.apply_route();
        }

        // Жизненный цикл локальной модели при смене режима или настроек
        let mode_left_local = old_mode.uses_local() && !self.cfg.recognition_mode.uses_local();
        let mode_entered_local = !old_mode.uses_local() && self.cfg.recognition_mode.uses_local();
        let device_changed = old_local.device != self.cfg.local.device;
        let keep_turned_off = old_local.keep_loaded && !self.cfg.local.keep_loaded;
        let keep_turned_on = !old_local.keep_loaded && self.cfg.local.keep_loaded;

        let model_changed = old_local.model != self.cfg.local.model || old_local.language != self.cfg.local.language;
        if model_changed {
            self.local.send(LocalCmd::Configure {
                model: self.cfg.local.model.clone(),
                language: self.cfg.local.language.clone(),
            });
        }
        if mode_left_local {
            // Unload в FIFO-очереди verba-local освободит видеопамять сразу после текущей операции
            self.local_manual_unloaded = false;
            self.local_idle_unloaded = false;
            self.local_auto_load_sent = false;
            self.local_unload_pending = true;
            self.local.send(LocalCmd::Disconnect);
        } else if mode_entered_local || (model_changed && self.cfg.recognition_mode.uses_local()) {
            if model_changed {
                self.local.send(LocalCmd::Unload);
            }
            self.local_manual_unloaded = false;
            self.local_idle_unloaded = false;
            self.local_auto_load_sent = false;
            self.local_unload_pending = false;
            self.local.send(LocalCmd::Probe { discover_devices: true });
        } else if self.cfg.recognition_mode.uses_local() {
            if keep_turned_off {
                self.reconcile_local_model();
            } else if device_changed {
                if self.local_snap.loaded()
                    || (self.local_snap.installed()
                        && self.cfg.local.keep_loaded
                        && !self.local_manual_unloaded
                        && self.local_snap.load_error.is_none()
                        && !self.local_snap.devices.is_empty())
                {
                    self.local_idle_unloaded = false;
                    self.local_unload_pending = false;
                    self.local.send(LocalCmd::Load { device: self.cfg.local.device.clone() });
                }
            } else if keep_turned_on
                && self.local_snap.installed()
                && !self.local_snap.loaded()
                && !self.local_manual_unloaded
                && self.local_snap.load_error.is_none()
                && !self.local_snap.devices.is_empty()
            {
                self.local_idle_unloaded = false;
                self.local_unload_pending = false;
                self.local.send(LocalCmd::Load { device: self.cfg.local.device.clone() });
            }
        }
        self.overlay.set_position(overlay);
        self.publish();
    }

    fn reload_if_changed(&mut self) {
        let path = self.paths.config_file();
        let m = config::modified(&path);
        if m.is_none() || m == self.cfg_modified {
            return;
        }
        self.cfg_modified = m;
        match config::load(&path) {
            Ok(l) => {
                if self.recording.is_some() {
                    self.cfg_modified = None;
                    return;
                }
                self.cloud_locked_by_broken_config = false;
                info!("настройки перечитаны");
                self.adopt(l.config, l.bindings);
            }
            Err(e) => {
                warn!("{e}");
                self.ui.notify(e);
            }
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        self.capture_tick(now);
        if let Some(rec) = self.recording {
            let limit = Duration::from_secs(u64::from(self.cfg.recording.max_seconds));
            if now.duration_since(rec.pressed_at) >= limit {
                info!("диктовка #{}: лимит длины {} с — останавливаю", rec.id, self.cfg.recording.max_seconds);
                self.ui.notify(format!(
                    "Запись дошла до лимита {} с — отправляю. Лимит — recording.max_seconds в настройках",
                    self.cfg.recording.max_seconds
                ));
                self.machine.reset();
                self.stop();
                return;
            }
            // сторож удержания: проверяем сохранённое сочетание активной диктовки (работает и после смены режима)
            if self.machine.holding() && hook::binding_mods_released(rec.binding) {
                let since = *self.mods_released_since.get_or_insert(now);
                if now.duration_since(since) >= LOST_RELEASE_AFTER {
                    warn!("диктовка #{}: отпускание сочетания потерялось — останавливаю по модификаторам", rec.id);
                    self.machine.reset();
                    self.machine.forget_hold();
                    MATCHER.reset_held();
                    self.stop();
                }
            } else {
                self.mods_released_since = None;
            }
        } else {
            if now.duration_since(self.last_cfg_check) >= Duration::from_secs(3) {
                self.last_cfg_check = now;
                self.reload_if_changed();
            }
            // Автовыгрузка локальной модели по простою, если задана (без повторного спама Unload)
            if self.cfg.recognition_mode.uses_local()
                && self.cfg.local.keep_loaded
                && self.cfg.local.idle_unload_minutes > 0
                && self.local_snap.loaded()
                && !self.local_busy()
                && !self.local_unload_pending
            {
                let idle_limit = Duration::from_secs(u64::from(self.cfg.local.idle_unload_minutes) * 60);
                if self.last_local_used.is_some_and(|t| now.duration_since(t) >= idle_limit) {
                    info!("Локальная модель: простой {} мин — выгружаю из видеопамяти", self.cfg.local.idle_unload_minutes);
                    self.local_idle_unloaded = true;
                    self.local_unload_pending = true;
                    self.local.send(LocalCmd::Unload);
                }
            }
        }
    }

    fn resolved_local_device_name(&self) -> String {
        if let RuntimeState::Loaded { device_name, .. } = &self.local_snap.runtime {
            return device_name.clone();
        }
        crate::local::service::pick_device(&self.local_snap.devices, self.cfg.local.device.as_deref())
            .map(|d| d.description.clone())
            .unwrap_or_default()
    }

    fn local_can_load(&self) -> bool {
        self.local_snap.installed()
            && self.local_snap.load_error.is_none()
            && crate::local::service::pick_device(&self.local_snap.devices, self.cfg.local.device.as_deref()).is_ok()
    }

    fn publish(&self) {
        let status = if self.recording.is_some() {
            Status::Recording
        } else if self.finalizing.is_some() || self.in_flight.is_some() || !self.dictations.is_empty() {
            Status::Transcribing
        } else {
            Status::Ready
        };
        let proxy = self.cfg.proxy.as_ref().map(|p| format!("{}:{}", p.host, p.port));
        let history: Vec<String> = self.history.iter().cloned().collect();
        let mode = self.cfg.recognition_mode;
        let engine = self.cfg.engine;
        let (paused, error, has_key) = (self.paused, self.error.clone(), self.has_key || engine == Engine::Codex || mode == RecognitionMode::Local);
        let model = match engine {
            Engine::OpenRouter => self.cfg.openrouter.model.clone(),
            Engine::Codex => "вход Codex".to_string(),
        };
        let models = self.cfg.openrouter.models.clone();
        let labels = (self.bindings.pause.label(), self.bindings.dictate.label(), self.bindings.paste_last.label());
        let local_installed = self.local_snap.installed();
        let local_loaded = self.local_snap.loaded();
        let local_loading = self.local_snap.loading();
        let local_can_load = self.local_can_load();
        let local_device = self.resolved_local_device_name();
        let active_engine = self.active_engine_label();
        let pending_id = self.pending.as_ref().map(|p| p.id);
        let pending_origin = self.pending.as_ref().map(|p| p.origin);
        self.ui.update(move |s| {
            s.status = status;
            s.paused = paused;
            s.error = error;
            s.recognition_mode = mode;
            s.engine = engine.label().into();
            s.codex = engine == Engine::Codex;
            s.model = model;
            s.models = models;
            s.local_installed = local_installed;
            s.local_loaded = local_loaded;
            s.local_loading = local_loading;
            s.local_can_load = local_can_load;
            s.local_device = local_device;
            s.active_engine = active_engine;
            s.pending_id = pending_id;
            s.pending_origin = pending_origin;
            s.history = history;
            s.pause_label = labels.0;
            s.dictate_label = labels.1;
            s.paste_last_label = labels.2;
            s.has_key = has_key;
            s.proxy = proxy;
        });
        self.push_view();
    }

    /// Окно настроек открыто — шлём ему состояние, если оно изменилось.
    fn push_view(&self) {
        if !self.prefs.open {
            return;
        }
        let v = self.settings_view();
        let mut shown = self.shown_view.borrow_mut();
        if shown.as_ref() != Some(&v) {
            *shown = Some(v.clone());
            settings::push(settings::Msg::View(Box::new(v)));
        }
    }
}

/// Открыть файл программой по умолчанию; связи нет — Блокнотом.
fn open_file(path: &Path) {
    let path = path.to_path_buf();
    let _ = std::thread::Builder::new().name("verba-open".into()).spawn(move || {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let p: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let r = ShellExecuteW(None, w!("open"), PCWSTR(p.as_ptr()), None, None, SW_SHOWNORMAL);
            if r.0 as isize <= 32 {
                let quoted: Vec<u16> =
                    format!("\"{}\"", path.display()).encode_utf16().chain(std::iter::once(0)).collect();
                ShellExecuteW(None, w!("open"), w!("notepad.exe"), PCWSTR(quoted.as_ptr()), None, SW_SHOWNORMAL);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_last_never_leaks_local_audio_to_cloud() {
        assert_eq!(
            plan_paste_last(AudioOrigin::Local, RecognitionMode::Local, Engine::Codex),
            PasteLastPlan::Retry(ActiveBackend::Local)
        );
        assert_eq!(
            plan_paste_last(AudioOrigin::Local, RecognitionMode::Hybrid, Engine::Codex),
            PasteLastPlan::Retry(ActiveBackend::Local)
        );
        assert_eq!(
            plan_paste_last(AudioOrigin::Local, RecognitionMode::Online, Engine::Codex),
            PasteLastPlan::RefuseLocalOffline,
            "локальная запись не должна уходить в сеть при смене режима на онлайн"
        );
        assert_eq!(
            plan_paste_last(AudioOrigin::Online, RecognitionMode::Online, Engine::OpenRouter),
            PasteLastPlan::Retry(ActiveBackend::Online(Engine::OpenRouter))
        );
        assert_eq!(
            plan_paste_last(AudioOrigin::Online, RecognitionMode::Hybrid, Engine::Codex),
            PasteLastPlan::Retry(ActiveBackend::Online(Engine::Codex))
        );
        assert_eq!(
            plan_paste_last(AudioOrigin::Online, RecognitionMode::Local, Engine::Codex),
            PasteLastPlan::RefuseOnlineInLocalMode
        );
    }

    #[test]
    fn hotkey_routing_matches_three_modes() {
        assert_eq!(
            resolve_hotkey_backend(HotkeyId::Dictate, RecognitionMode::Local, Engine::Codex),
            Some((ActiveBackend::Local, AudioOrigin::Local))
        );
        assert_eq!(
            resolve_hotkey_backend(HotkeyId::OnlineDictate, RecognitionMode::Local, Engine::Codex),
            None
        );
        assert_eq!(
            resolve_hotkey_backend(HotkeyId::Dictate, RecognitionMode::Online, Engine::Codex),
            Some((ActiveBackend::Online(Engine::Codex), AudioOrigin::Online))
        );
        assert_eq!(
            resolve_hotkey_backend(HotkeyId::OnlineDictate, RecognitionMode::Online, Engine::Codex),
            None
        );
        assert_eq!(
            resolve_hotkey_backend(HotkeyId::Dictate, RecognitionMode::Hybrid, Engine::Codex),
            Some((ActiveBackend::Local, AudioOrigin::Local))
        );
        assert_eq!(
            resolve_hotkey_backend(HotkeyId::OnlineDictate, RecognitionMode::Hybrid, Engine::Codex),
            Some((ActiveBackend::Online(Engine::Codex), AudioOrigin::Online))
        );
    }
}
