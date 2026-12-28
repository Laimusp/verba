//! Интеграционные тесты контроллера, трёх режимов распознавания, гибрида,
//! приватности локальной записи, отмены, защиты от гонок и отсутствия GPU.
//!
//! Работают на реальном `Controller` без буфера обмена, без живых сервисов и без реального хука.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, Sender};
use tokio::sync::mpsc;

use verba::audio::dsp::{self, Processed};
use verba::audio::recorder::{AudioCmd, AudioEvent};
use verba::config::{AudioOrigin, Config, Engine, HotkeyMode, Paths, RecognitionMode};
use verba::controller::{Channels, Controller, Parts};
use verba::hotkey::hook::{HookEvent, HookThread, HotkeyId};
use verba::local::{
    GpuInfo, InstallState, LocalAnswer, LocalCmd, LocalEvent, LocalFailure, LocalService, LocalSnapshot, RuntimeState,
};
use verba::net::codex;
use verba::net::service::{NetCmd, NetEvent, NetService};
use verba::net::{Answer, Failure};
use verba::tray::{MenuCmd, Status, UiEvent, UiHandle, UiState};

struct Harness {
    hook_tx: Sender<HookEvent>,
    audio_tx: Sender<AudioEvent>,
    audio_cmd_rx: Receiver<AudioCmd>,
    net_ev_tx: Sender<NetEvent>,
    net_cmd_rx: mpsc::UnboundedReceiver<NetCmd>,
    local_ev_tx: Sender<LocalEvent>,
    local_cmd_rx: Receiver<LocalCmd>,
    ui_tx: Sender<UiEvent>,
    ui_state: Arc<Mutex<UiState>>,
    pastes: Arc<Mutex<Vec<(u64, String)>>>,
    dir: std::path::PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Harness {
    fn start(tag: &str, cfg: Config) -> Self {
        Self::start_ex(tag, cfg, false, |_| {})
    }

    fn start_ex(tag: &str, mut cfg: Config, config_broken: bool, prep: impl FnOnce(&Paths)) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "verba-ctrl-{tag}-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths { config_dir: dir.clone(), data_dir: dir.clone() };
        prep(&paths);
        cfg.paste.remember_field = false;
        cfg.paste.trailing_space = false;
        cfg.sounds.recording = false;
        cfg.sounds.pause = false;
        cfg.sounds.errors = false;
        let bindings = cfg.validate().unwrap();
        if !config_broken {
            verba::config::save(&paths.config_file(), &cfg).unwrap();
        }
        let cfg_modified = verba::config::modified(&paths.config_file());

        let (ui, ui_state) = UiHandle::dummy();
        let (hook_tx, hook_rx) = unbounded();
        let (audio_cmd_tx, audio_cmd_rx) = unbounded();
        let (audio_tx, audio_rx) = unbounded();
        let (net_cmd_tx, net_cmd_rx) = mpsc::unbounded_channel();
        let (net_ev_tx, net_ev_rx) = unbounded();
        let (local_cmd_tx, local_cmd_rx) = unbounded();
        let (local_ev_tx, local_ev_rx) = unbounded();
        let (ui_tx, ui_rx) = unbounded();
        let (paste_tx, paste_rx) = unbounded();
        let (_target_tx, target_rx) = unbounded();
        let (_capture_tx, capture_rx) = unbounded();

        let pastes = Arc::new(Mutex::new(Vec::new()));
        let sink_pastes = pastes.clone();
        let paste_override = Some(Arc::new(move |id: u64, text: String| {
            sink_pastes.lock().unwrap().push((id, text));
        }) as Arc<dyn Fn(u64, String) + Send + Sync>);

        let parts = Parts {
            paths,
            cfg,
            bindings,
            cfg_modified,
            config_broken,
            ui,
            net: NetService::from_channel(net_cmd_tx),
            local: LocalService::from_channel(local_cmd_tx),
            audio: audio_cmd_tx,
            hook: HookThread::dummy(),
            paste_tx,
            paste_override,
            targets: None,
            overlay: None,
            ui_tx: ui_tx.clone(),
            epoch: Instant::now(),
        };
        let ch = Channels {
            hook: hook_rx,
            audio: audio_rx,
            net: net_ev_rx,
            local: local_ev_rx,
            ui: ui_rx,
            paste: paste_rx,
            target: target_rx,
            capture: capture_rx,
        };
        let thread = std::thread::spawn(move || {
            Controller::new(parts).run(ch);
        });
        Self {
            hook_tx,
            audio_tx,
            audio_cmd_rx,
            net_ev_tx,
            net_cmd_rx,
            local_ev_tx,
            local_cmd_rx,
            ui_tx,
            ui_state,
            pastes,
            dir,
            thread: Some(thread),
        }
    }

    fn send_local_ready(&self) {
        let gpu = GpuInfo {
            id: "uuid-gpu0".into(),
            name: "Vulkan0".into(),
            description: "Test Vulkan GPU".into(),
            discrete: true,
            memory_total_mb: 16384,
        };
        self.local_ev_tx
            .send(LocalEvent::Snapshot(LocalSnapshot {
                installed_runtime: true,
                installed_model: true,
                install: InstallState::Idle,
                runtime: RuntimeState::Loaded {
                    device_id: gpu.id.clone(),
                    device_name: gpu.description.clone(),
                    vram_used_mb: Some(314),
                    load_ms: 500,
                },
                devices: vec![gpu],
                load_error: None,
                restart_needed: false,
            }))
            .unwrap();
    }

    fn record_speech(&self, trigger: HotkeyId) -> u64 {
        let now = Instant::now();
        self.hook_tx.send(HookEvent { id: trigger, pressed: true, at: now }).unwrap();
        let id = loop {
            match self.audio_cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                AudioCmd::Start { id } => break id,
                _ => continue,
            }
        };
        self.audio_tx
            .send(AudioEvent::Started { id, open_ms: 5, device: "TestMic".into() })
            .unwrap();
        self.hook_tx
            .send(HookEvent { id: trigger, pressed: false, at: now + Duration::from_millis(500) })
            .unwrap();
        loop {
            match self.audio_cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                AudioCmd::Stop { id: sid, .. } if sid == id => break,
                _ => continue,
            }
        }
        let wav = dsp::wav(&[1000i16; 1600], 16_000);
        self.audio_tx
            .send(AudioEvent::Finished {
                id,
                processed: Processed { wav, total_ms: 500, sent_ms: 500, speech_ms: 400 },
                encode_ms: 2,
                device_lost: false,
            })
            .unwrap();
        id
    }

    fn recv_local_transcribe(&self) -> (u64, Arc<std::sync::atomic::AtomicBool>, bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(LocalCmd::Transcribe { id, abort, unload_after, .. }) =
                self.local_cmd_rx.recv_timeout(Duration::from_millis(50))
            {
                return (id, abort, unload_after);
            }
        }
        panic!("expected LocalCmd::Transcribe");
    }

    fn recv_net_transcribe(&mut self) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.net_cmd_rx.try_recv() {
                Ok(NetCmd::Transcribe { id, .. }) => return id,
                Ok(_) => continue,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("expected NetCmd::Transcribe");
    }

    fn drain_net_transcribes(&mut self) -> Vec<u64> {
        let mut out = Vec::new();
        while let Ok(cmd) = self.net_cmd_rx.try_recv() {
            if let NetCmd::Transcribe { id, .. } = cmd {
                out.push(id);
            }
        }
        out
    }

    fn drain_local_cmds(&self) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(cmd) = self.local_cmd_rx.try_recv() {
            let tag = match cmd {
                LocalCmd::Probe { .. } => "probe",
                LocalCmd::Install { .. } => "install",
                LocalCmd::CancelInstall => "cancel_install",
                LocalCmd::Load { .. } => "load",
                LocalCmd::Unload | LocalCmd::Disconnect => "unload",
                LocalCmd::Transcribe { .. } => "transcribe",
                LocalCmd::Check { .. } => "check",
                LocalCmd::Shutdown => "shutdown",
                _ => "other",
            };
            out.push(tag.into());
        }
        out
    }

    fn wait_pastes(&self, want: usize) -> Vec<(u64, String)> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let p = self.pastes.lock().unwrap().clone();
            if p.len() >= want {
                return p;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        self.pastes.lock().unwrap().clone()
    }

    fn wait_pending_origin(&self, want: Option<AudioOrigin>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.ui_state.lock().unwrap().pending_origin == want {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("expected pending_origin {:?}, got {:?}", want, self.ui_state.lock().unwrap().pending_origin);
    }

    fn wait_status(&self, want: Status) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.ui_state.lock().unwrap().status == want {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!("expected status {:?}, got {:?}", want, self.ui_state.lock().unwrap().status);
    }

    fn ok_net_answer(text: &str) -> Answer {
        Answer {
            status: 200,
            json: Some(serde_json::json!({ "text": text })),
            attempts: vec![],
            winner: 0,
            ms: 120,
        }
    }

    fn ok_local_answer(text: &str) -> LocalAnswer {
        LocalAnswer {
            text: text.into(),
            device: "Test Vulkan GPU".into(),
            load_ms: 0,
            run_ms: 85,
            mel_ms: 5.0,
            encode_ms: 40.0,
            decode_ms: 35.0,
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.ui_tx.send(UiEvent::Menu(MenuCmd::Exit));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn cfg_with(mode: RecognitionMode, engine: Engine, online_hotkey: Option<&str>) -> Config {
    let mut c = Config { recognition_mode: mode, engine, ..Default::default() };
    c.hotkeys.online_dictate = online_hotkey.map(str::to_string);
    c
}

#[test]
fn three_modes_and_tray_switch_route_and_unload_cleanly() {
    let cfg = cfg_with(RecognitionMode::Online, Engine::Codex, Some("ctrl+shift+space"));
    let mut h = Harness::start("modes", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(50));
    h.drain_local_cmds();

    // 1. Режим Онлайн — основная клавиша идёт в сеть
    let id1 = h.record_speech(HotkeyId::Dictate);
    assert_eq!(h.recv_net_transcribe(), id1);
    h.net_ev_tx
        .send(NetEvent::Transcribed {
            id: id1,
            engine: Engine::Codex,
            result: Ok(Harness::ok_net_answer("онлайн текст")),
            sent_at: Instant::now(),
            trace: codex::Trace::default(),
        })
        .unwrap();
    assert_eq!(h.wait_pastes(1), vec![(id1, "онлайн текст".into())]);

    // 2. Переключение из трея на «На компьютере» — со следующей диктовки идёт локально, сеть молчит
    h.ui_tx.send(UiEvent::Menu(MenuCmd::SelectRecognitionMode(RecognitionMode::Local))).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(h.ui_state.lock().unwrap().recognition_mode, RecognitionMode::Local);
    let _ = h.drain_net_transcribes();

    let id2 = h.record_speech(HotkeyId::Dictate);
    let (lid, _, unload_after) = h.recv_local_transcribe();
    assert_eq!(lid, id2);
    assert!(!unload_after, "по умолчанию держим модель в памяти");
    h.local_ev_tx
        .send(LocalEvent::Transcribed {
            id: id2,
            result: Ok(Harness::ok_local_answer("локальный текст")),
            started_at: Instant::now(),
        })
        .unwrap();
    assert_eq!(h.wait_pastes(2)[1], (id2, "локальный текст".into()));
    assert!(h.drain_net_transcribes().is_empty(), "в локальном режиме звук не уходит в сеть");

    // 3. Переключение на «Гибрид» — основная клавиша локально, отдельная — разово онлайн
    h.ui_tx.send(UiEvent::Menu(MenuCmd::SelectRecognitionMode(RecognitionMode::Hybrid))).unwrap();
    std::thread::sleep(Duration::from_millis(40));

    let id3 = h.record_speech(HotkeyId::Dictate);
    assert_eq!(h.recv_local_transcribe().0, id3);
    h.local_ev_tx
        .send(LocalEvent::Transcribed {
            id: id3,
            result: Ok(Harness::ok_local_answer("гибрид локально")),
            started_at: Instant::now(),
        })
        .unwrap();
    assert_eq!(h.wait_pastes(3)[2], (id3, "гибрид локально".into()));

    let id4 = h.record_speech(HotkeyId::OnlineDictate);
    assert_eq!(h.recv_net_transcribe(), id4);
    h.net_ev_tx
        .send(NetEvent::Transcribed {
            id: id4,
            engine: Engine::Codex,
            result: Ok(Harness::ok_net_answer("гибрид онлайн")),
            sent_at: Instant::now(),
            trace: codex::Trace::default(),
        })
        .unwrap();
    assert_eq!(h.wait_pastes(4)[3], (id4, "гибрид онлайн".into()));

    // 4. Отключение локального режима (переход в Онлайн) ставит Unload в очередь за локальным потоком
    h.drain_local_cmds();
    h.ui_tx.send(UiEvent::Menu(MenuCmd::SelectRecognitionMode(RecognitionMode::Online))).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(h.drain_local_cmds().contains(&"unload".to_string()));
}

#[test]
fn local_failure_never_leaks_audio_online_without_explicit_choice() {
    let cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    let mut h = Harness::start("privacy", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));

    // Локальная диктовка падает (например, нет видеокарты Vulkan)
    let id1 = h.record_speech(HotkeyId::Dictate);
    assert_eq!(h.recv_local_transcribe().0, id1);
    h.local_ev_tx
        .send(LocalEvent::Transcribed {
            id: id1,
            result: Err(LocalFailure::Error("видеокарта с поддержкой Vulkan не найдена".into())),
            started_at: Instant::now(),
        })
        .unwrap();
    h.wait_status(Status::Ready);
    assert_eq!(h.ui_state.lock().unwrap().pending_origin, Some(AudioOrigin::Local));
    assert!(h.drain_net_transcribes().is_empty(), "при сбое локально звук не отправлен в сеть");

    // Ctrl+Alt+V в гибриде повторяет ЛОКАЛЬНО, а не онлайн
    h.hook_tx.send(HookEvent { id: HotkeyId::PasteLast, pressed: true, at: Instant::now() }).unwrap();
    let (id2, _, _) = h.recv_local_transcribe();
    assert!(h.drain_net_transcribes().is_empty(), "Ctrl+Alt+V не сливает локальную запись в сеть");
    h.local_ev_tx
        .send(LocalEvent::Transcribed {
            id: id2,
            result: Err(LocalFailure::Error("видеокарта с поддержкой Vulkan не найдена".into())),
            started_at: Instant::now(),
        })
        .unwrap();
    h.wait_status(Status::Ready);

    // Даже после смены режима на «Онлайн» Ctrl+Alt+V НЕ сливает локальную запись в сеть
    h.ui_tx.send(UiEvent::Menu(MenuCmd::SelectRecognitionMode(RecognitionMode::Online))).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    h.hook_tx.send(HookEvent { id: HotkeyId::PasteLast, pressed: true, at: Instant::now() }).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        h.drain_net_transcribes().is_empty(),
        "после смены на Онлайн Ctrl+Alt+V обязан не отправлять локальный звук без явного выбора"
    );

    // Только явный выбор «Повторить онлайн» с актуальным pending_id отправляет ту же запись в облако и вставляет ровно один раз
    let pid = h.ui_state.lock().unwrap().pending_id.expect("pending_id");
    h.ui_tx.send(UiEvent::Menu(MenuCmd::RetryPendingOnline(pid))).unwrap();
    let id3 = h.recv_net_transcribe();
    h.net_ev_tx
        .send(NetEvent::Transcribed {
            id: id3,
            engine: Engine::Codex,
            result: Ok(Harness::ok_net_answer("повтор онлайн по выбору")),
            sent_at: Instant::now(),
            trace: codex::Trace::default(),
        })
        .unwrap();
    assert_eq!(h.wait_pastes(1), vec![(id3, "повтор онлайн по выбору".into())]);
    assert_eq!(h.ui_state.lock().unwrap().pending_origin, None);
}

#[test]
fn online_failure_can_be_retried_locally() {
    let cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    let mut h = Harness::start("online_to_local", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));

    let id1 = h.record_speech(HotkeyId::OnlineDictate);
    assert_eq!(h.recv_net_transcribe(), id1);
    h.net_ev_tx
        .send(NetEvent::Transcribed {
            id: id1,
            engine: Engine::Codex,
            result: Err(Failure::Unreachable { why: "нет сети".into(), attempts: vec![] }),
            sent_at: Instant::now(),
            trace: codex::Trace::default(),
        })
        .unwrap();
    h.wait_status(Status::Ready);
    assert_eq!(h.ui_state.lock().unwrap().pending_origin, Some(AudioOrigin::Online));

    // Явный повтор локально с актуальным pending_id
    let pid = h.ui_state.lock().unwrap().pending_id.expect("pending_id");
    h.ui_tx.send(UiEvent::Menu(MenuCmd::RetryPendingLocal(pid))).unwrap();
    let (id2, _, _) = h.recv_local_transcribe();
    h.local_ev_tx
        .send(LocalEvent::Transcribed {
            id: id2,
            result: Ok(Harness::ok_local_answer("спасено локально")),
            started_at: Instant::now(),
        })
        .unwrap();
    assert_eq!(h.wait_pastes(1), vec![(id2, "спасено локально".into())]);
    assert_eq!(h.ui_state.lock().unwrap().pending_origin, None);
}

#[test]
fn cancel_mode_switch_and_late_results_never_double_paste() {
    let cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    let mut h = Harness::start("cancel_race", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));

    // 1. Отмена Esc во время локального прогона + запоздалый ответ Ok не вставляется
    let id1 = h.record_speech(HotkeyId::Dictate);
    let (lid, abort, _) = h.recv_local_transcribe();
    assert_eq!(lid, id1);
    h.hook_tx.send(HookEvent { id: HotkeyId::Cancel, pressed: true, at: Instant::now() }).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    assert!(abort.load(std::sync::atomic::Ordering::Relaxed), "Esc поднял флаг отмены нативного прогона");

    // Приходит запоздалый Ok по отменённому id — должен быть проигнорирован
    h.local_ev_tx
        .send(LocalEvent::Transcribed {
            id: id1,
            result: Ok(Harness::ok_local_answer("запоздалый локальный")),
            started_at: Instant::now(),
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(h.pastes.lock().unwrap().is_empty(), "запоздалый результат после Esc не должен вставляться");

    // 2. Дублирующий/повторный результат после смены режима — ровно одна вставка
    let id2 = h.record_speech(HotkeyId::OnlineDictate);
    assert_eq!(h.recv_net_transcribe(), id2);
    // Смена режима во время ожидания ответа
    h.ui_tx.send(UiEvent::Menu(MenuCmd::SelectRecognitionMode(RecognitionMode::Local))).unwrap();
    std::thread::sleep(Duration::from_millis(30));

    for _ in 0..2 {
        h.net_ev_tx
            .send(NetEvent::Transcribed {
                id: id2,
                engine: Engine::Codex,
                result: Ok(Harness::ok_net_answer("одна вставка")),
                sent_at: Instant::now(),
                trace: codex::Trace::default(),
            })
            .unwrap();
    }
    let pastes = h.wait_pastes(1);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(h.pastes.lock().unwrap().len(), 1, "дубль не вызвал двойную вставку: {pastes:?}");
}

#[test]
fn never_runs_two_engines_simultaneously() {
    let mut cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    cfg.hotkeys.mode = HotkeyMode::Hold;
    let mut h = Harness::start("no_two_engines", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));
    h.drain_local_cmds();

    // Запускаем онлайн-диктовку, ответ держим в полёте
    let id1 = h.record_speech(HotkeyId::OnlineDictate);
    assert_eq!(h.recv_net_transcribe(), id1);

    // Пока онлайн в работе — пробуем нажать локальную клавишу: второй движок не должен стартовать
    let now = Instant::now();
    h.hook_tx.send(HookEvent { id: HotkeyId::Dictate, pressed: true, at: now }).unwrap();
    h.hook_tx
        .send(HookEvent { id: HotkeyId::Dictate, pressed: false, at: now + Duration::from_millis(200) })
        .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !h.drain_local_cmds().contains(&"transcribe".to_string()),
        "локальный движок не должен запускаться одновременно с онлайном"
    );
    assert!(h.audio_cmd_rx.try_recv().is_err(), "микрофон не должен начинать запись поверх активного распознавания");

    // Завершаем онлайн — теперь локальный снова доступен
    h.net_ev_tx
        .send(NetEvent::Transcribed {
            id: id1,
            engine: Engine::Codex,
            result: Ok(Harness::ok_net_answer("первый")),
            sent_at: Instant::now(),
            trace: codex::Trace::default(),
        })
        .unwrap();
    assert_eq!(h.wait_pastes(1), vec![(id1, "первый".into())]);

    let id2 = h.record_speech(HotkeyId::Dictate);
    assert_eq!(h.recv_local_transcribe().0, id2);
    h.local_ev_tx
        .send(LocalEvent::Transcribed {
            id: id2,
            result: Ok(Harness::ok_local_answer("второй")),
            started_at: Instant::now(),
        })
        .unwrap();
    assert_eq!(h.wait_pastes(2)[1], (id2, "второй".into()));
}

#[test]
fn manual_unload_and_reload_commands_work() {
    let cfg = cfg_with(RecognitionMode::Local, Engine::OpenRouter, None);
    let h = Harness::start("unload", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));
    h.drain_local_cmds();

    h.ui_tx.send(UiEvent::Menu(MenuCmd::LocalUnload)).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(h.drain_local_cmds().contains(&"unload".to_string()));

    // После ручной выгрузки снимок Unloaded не должен тут же запускать автозагрузку обратно
    h.local_ev_tx
        .send(LocalEvent::Snapshot(LocalSnapshot {
            installed_runtime: true,
            installed_model: true,
            install: InstallState::Idle,
            runtime: RuntimeState::Unloaded,
            devices: vec![],
            load_error: None,
            restart_needed: false,
        }))
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(!h.drain_local_cmds().contains(&"load".to_string()), "после ручной выгрузки модель не должна сама грузиться обратно");

    // Ручная загрузка отправляет Load
    h.ui_tx.send(UiEvent::Menu(MenuCmd::LocalLoad)).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(h.drain_local_cmds().contains(&"load".to_string()));
}

#[test]
fn real_local_service_when_not_installed_fails_cleanly_without_network() {
    let dir = std::env::temp_dir().join(format!("verba-locsvc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = Paths { config_dir: dir.clone(), data_dir: dir.clone() };
    let (ev_tx, ev_rx) = unbounded();
    let svc = LocalService::spawn(paths, verba::local::InstallSources::default(), ev_tx).unwrap();

    // Начальный снимок — не установлено
    let first = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let LocalEvent::Snapshot(snap) = first else { panic!("expected Snapshot") };
    assert!(!snap.installed());

    // Попытка распознавания без установки даёт честную ошибку
    let wav = Arc::new(dsp::wav(&[1000i16; 1600], 16_000));
    svc.send(LocalCmd::Transcribe {
        id: 7,
        wav,
        local: Default::default(),
        unload_after: false,
        abort: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let ev = loop {
        match ev_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            LocalEvent::Transcribed { id: 7, result, .. } => break result,
            _ => continue,
        }
    };
    let Err(LocalFailure::Error(msg)) = ev else { panic!("expected local error") };
    assert!(msg.contains("Скачать") || msg.contains("не установлена"), "{msg}");
    svc.send(LocalCmd::Shutdown);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn real_net_unreachable_fails_and_explicit_local_retry_succeeds() {
    use base64::Engine as _;

    // Занимаем порт на localhost и закрываем, чтобы получить гарантированный отказ соединения
    let unused_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let dir = std::env::temp_dir().join(format!("verba-unreach-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Фейковый auth.json с неистёкшим JWT — реальный auth.json владельца не трогаем
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let payload = serde_json::json!({ "exp": exp }).to_string();
    let jwt = format!(
        "e30.{}.sig",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes())
    );
    let auth = serde_json::json!({
        "auth_mode": "chatgpt",
        "tokens": { "access_token": jwt, "account_id": "acc_test" }
    });
    std::fs::write(dir.join("auth.json"), auth.to_string()).unwrap();
    // SAFETY: интеграционный тест в отдельном процессе, CODEX_HOME задаётся только здесь
    unsafe { std::env::set_var("CODEX_HOME", &dir) };

    let mut cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    cfg.codex.base_url = format!("http://127.0.0.1:{unused_port}");
    cfg.paste.remember_field = false;
    cfg.paste.trailing_space = false;
    cfg.sounds.recording = false;
    cfg.sounds.pause = false;
    cfg.sounds.errors = false;
    let bindings = cfg.validate().unwrap();
    let paths = Paths { config_dir: dir.clone(), data_dir: dir.clone() };
    verba::config::save(&paths.config_file(), &cfg).unwrap();

    let (ui, ui_state) = UiHandle::dummy();
    let (hook_tx, hook_rx) = unbounded();
    let (audio_cmd_tx, audio_cmd_rx) = unbounded();
    let (audio_tx, audio_rx) = unbounded();
    let (net_ev_tx, net_ev_rx) = unbounded();
    let net = NetService::spawn(verba::net::Route { base_url: cfg.openrouter.base_url.clone(), proxy: None }, net_ev_tx).unwrap();
    let (local_cmd_tx, local_cmd_rx) = unbounded();
    let (local_ev_tx, local_ev_rx) = unbounded();
    let (ui_tx, ui_rx) = unbounded();
    let (paste_tx, paste_rx) = unbounded();
    let (_target_tx, target_rx) = unbounded();
    let (_capture_tx, capture_rx) = unbounded();

    let pastes = Arc::new(Mutex::new(Vec::new()));
    let sp = pastes.clone();
    let parts = Parts {
        paths: paths.clone(),
        cfg,
        bindings,
        cfg_modified: verba::config::modified(&paths.config_file()),
        config_broken: false,
        ui,
        net,
        local: LocalService::from_channel(local_cmd_tx),
        audio: audio_cmd_tx,
        hook: HookThread::dummy(),
        paste_tx,
        paste_override: Some(Arc::new(move |id, text| sp.lock().unwrap().push((id, text)))),
        targets: None,
        overlay: None,
        ui_tx: ui_tx.clone(),
        epoch: Instant::now(),
    };
    let ch = Channels {
        hook: hook_rx,
        audio: audio_rx,
        net: net_ev_rx,
        local: local_ev_rx,
        ui: ui_rx,
        paste: paste_rx,
        target: target_rx,
        capture: capture_rx,
    };
    let thread = std::thread::spawn(move || Controller::new(parts).run(ch));

    // Локальный движок готов
    let gpu = GpuInfo {
        id: "uuid-gpu0".into(),
        name: "Vulkan0".into(),
        description: "Test Vulkan GPU".into(),
        discrete: true,
        memory_total_mb: 16384,
    };
    local_ev_tx
        .send(LocalEvent::Snapshot(LocalSnapshot {
            installed_runtime: true,
            installed_model: true,
            install: InstallState::Idle,
            runtime: RuntimeState::Loaded {
                device_id: gpu.id.clone(),
                device_name: gpu.description.clone(),
                vram_used_mb: Some(314),
                load_ms: 400,
            },
            devices: vec![gpu],
            load_error: None,
            restart_needed: false,
        }))
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));

    // Разовый онлайн по недоступному адресу → реальный сетевой сбой, pending.origin == Online
    let now = Instant::now();
    hook_tx.send(HookEvent { id: HotkeyId::OnlineDictate, pressed: true, at: now }).unwrap();
    let id = loop {
        if let AudioCmd::Start { id } = audio_cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            break id;
        }
    };
    audio_tx.send(AudioEvent::Started { id, open_ms: 3, device: "TestMic".into() }).unwrap();
    hook_tx
        .send(HookEvent { id: HotkeyId::OnlineDictate, pressed: false, at: now + Duration::from_millis(400) })
        .unwrap();
    let wav = dsp::wav(&[1000i16; 1600], 16_000);
    audio_tx
        .send(AudioEvent::Finished {
            id,
            processed: Processed { wav, total_ms: 400, sent_ms: 400, speech_ms: 300 },
            encode_ms: 1,
            device_lost: false,
        })
        .unwrap();

    // На Windows 3 попытки на закрытый localhost занимают ~6 с — ждём до 15 с
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let st = ui_state.lock().unwrap();
        if st.status == Status::Ready && st.error.is_some() {
            break;
        }
        drop(st);
        std::thread::sleep(Duration::from_millis(50));
    }
    {
        let st = ui_state.lock().unwrap();
        assert_eq!(st.pending_origin, Some(AudioOrigin::Online));
        assert!(st.error.as_deref().unwrap_or("").contains("недоступен"), "{:?}", st.error);
    }

    // Явный повтор локально спасает запись
    let pid = ui_state.lock().unwrap().pending_id.expect("pending_id");
    ui_tx.send(UiEvent::Menu(MenuCmd::RetryPendingLocal(pid))).unwrap();
    let local_id = loop {
        if let Ok(LocalCmd::Transcribe { id, .. }) = local_cmd_rx.recv_timeout(Duration::from_secs(2)) {
            break id;
        }
    };
    local_ev_tx
        .send(LocalEvent::Transcribed {
            id: local_id,
            result: Ok(Harness::ok_local_answer("спасено без сети")),
            started_at: Instant::now(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && pastes.lock().unwrap().is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(*pastes.lock().unwrap(), vec![(local_id, "спасено без сети".into())]);
    assert_eq!(ui_state.lock().unwrap().pending_origin, None);

    let _ = ui_tx.send(UiEvent::Menu(MenuCmd::Exit));
    let _ = thread.join();
    unsafe { std::env::remove_var("CODEX_HOME") };
    let _ = std::fs::remove_dir_all(&dir);
}

/// Живой прогон `LocalService` на реальной видеокарте Vulkan: загрузка, прогрев, повторный прогон,
/// выгрузка и проверка освобождения видеопамяти. Запускается только вручную (`--ignored`) с
/// `VERBA_GPU_TEST_HOME` и `VERBA_GPU_TEST_WAV`; в обычном `cargo test` на чистой Windows не идёт.
#[test]
#[ignore]
fn live_gpu_load_transcribe_and_unload() {
    let home = std::path::PathBuf::from(std::env::var_os("VERBA_GPU_TEST_HOME").expect("VERBA_GPU_TEST_HOME"));
    let wav_path = std::path::PathBuf::from(std::env::var_os("VERBA_GPU_TEST_WAV").expect("VERBA_GPU_TEST_WAV"));
    let wav = Arc::new(std::fs::read(&wav_path).expect("read wav"));
    let paths = Paths { config_dir: home.clone(), data_dir: home };
    let (ev_tx, ev_rx) = unbounded();
    let svc = LocalService::spawn(paths, verba::local::InstallSources::default(), ev_tx).unwrap();

    // 1. Загрузка + прогрев
    svc.send(LocalCmd::Load { device: None });
    let loaded = loop {
        if let LocalEvent::Snapshot(s) = ev_rx.recv_timeout(Duration::from_secs(30)).unwrap() {
            if let RuntimeState::Loaded { device_name, vram_used_mb, load_ms, .. } = s.runtime {
                break (device_name, vram_used_mb, load_ms);
            }
            if let RuntimeState::Error(e) = s.runtime {
                panic!("load failed: {e}");
            }
        }
    };
    eprintln!("LOADED: dev={} vram={:?}MiB load_ms={}", loaded.0, loaded.1, loaded.2);

    // 2. Тёплый прогон (без сети, модель уже в видеопамяти)
    let abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
    svc.send(LocalCmd::Transcribe { id: 1, wav: wav.clone(), local: Default::default(), unload_after: false, abort });
    let ans = loop {
        if let LocalEvent::Transcribed { id: 1, result, .. } = ev_rx.recv_timeout(Duration::from_secs(30)).unwrap() {
            break result.expect("transcribe ok");
        }
    };
    eprintln!(
        "WARM RUN: run_ms={} (mel {:.0}, enc {:.0}, dec {:.0}), chars={}",
        ans.run_ms,
        ans.mel_ms,
        ans.encode_ms,
        ans.decode_ms,
        ans.text.chars().count()
    );
    assert!(!ans.text.trim().is_empty(), "распознанный текст не пустой");

    // 3. Ручная выгрузка
    svc.send(LocalCmd::Unload);
    loop {
        if let LocalEvent::Snapshot(s) = ev_rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            if matches!(s.runtime, RuntimeState::Unloaded) {
                eprintln!("UNLOADED cleanly");
                break;
            }
        }
    }

    // 4. Повторная загрузка + прогон с unload_after=true
    let abort2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
    svc.send(LocalCmd::Transcribe { id: 2, wav, local: Default::default(), unload_after: true, abort: abort2 });
    let ans2 = loop {
        if let LocalEvent::Transcribed { id: 2, result, .. } = ev_rx.recv_timeout(Duration::from_secs(30)).unwrap() {
            break result.expect("transcribe 2 ok");
        }
    };
    assert_eq!(ans2.text, ans.text, "повторный прогон после выгрузки даёт тот же текст");
    svc.send(LocalCmd::Shutdown);
}

#[test]
fn unknown_or_mismatched_pending_meta_never_leaks_online_after_restart() {
    let wav = dsp::wav(&[1200i16; 1600], 16_000);
    // Сценарий 1: pending.wav есть, метафайла нет — даже в режиме Онлайн Ctrl+Alt+V не шлёт его в облако
    let cfg = cfg_with(RecognitionMode::Online, Engine::Codex, None);
    let mut h = Harness::start_ex("pending_nometa", cfg, false, |paths| {
        std::fs::write(paths.pending_file(), &wav).unwrap();
    });
    h.wait_pending_origin(Some(AudioOrigin::Unknown));
    h.hook_tx.send(HookEvent { id: HotkeyId::PasteLast, pressed: true, at: Instant::now() }).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(h.drain_net_transcribes().is_empty(), "WAV без метафайла не должен уходить в сеть");
    drop(h);

    // Сценарий 2: старый метафайл с origin=online, но SHA-256 не совпадает с новым WAV → Unknown → не уходит в сеть
    let cfg2 = cfg_with(RecognitionMode::Online, Engine::Codex, None);
    let mut h2 = Harness::start_ex("pending_badsha", cfg2, false, |paths| {
        std::fs::write(paths.pending_file(), &wav).unwrap();
        std::fs::write(
            paths.pending_meta_file(),
            r#"{"origin":"online","wav_sha256":"0000000000000000000000000000000000000000000000000000000000000000"}"#,
        )
        .unwrap();
    });
    h2.wait_pending_origin(Some(AudioOrigin::Unknown));
    h2.hook_tx.send(HookEvent { id: HotkeyId::PasteLast, pressed: true, at: Instant::now() }).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(h2.drain_net_transcribes().is_empty(), "WAV с несовпавшим SHA-256 не должен уходить в сеть");
}

#[test]
fn stale_tray_pending_command_is_rejected_after_new_local_recording() {
    let cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    let mut h = Harness::start("stale_tray", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));

    // 1. Онлайн-запись A падает — запоминаем её pending_id (как будто меню трея открыто с ней)
    let id_a = h.record_speech(HotkeyId::OnlineDictate);
    assert_eq!(h.recv_net_transcribe(), id_a);
    h.net_ev_tx
        .send(NetEvent::Transcribed {
            id: id_a,
            engine: Engine::Codex,
            result: Err(Failure::Unreachable { why: "нет сети".into(), attempts: vec![] }),
            sent_at: Instant::now(),
            trace: codex::Trace::default(),
        })
        .unwrap();
    h.wait_status(Status::Ready);
    let stale_pid = h.ui_state.lock().unwrap().pending_id.expect("pending_id A");

    // 2. Локальная запись B падает и заменяет pending новым id
    let id_b = h.record_speech(HotkeyId::Dictate);
    assert_eq!(h.recv_local_transcribe().0, id_b);
    h.local_ev_tx
        .send(LocalEvent::Transcribed {
            id: id_b,
            result: Err(LocalFailure::Error("сбой GPU".into())),
            started_at: Instant::now(),
        })
        .unwrap();
    h.wait_status(Status::Ready);
    let fresh_pid = h.ui_state.lock().unwrap().pending_id.expect("pending_id B");
    assert_ne!(stale_pid, fresh_pid);

    // 3. Пользователь нажимает старый пункт меню трея с stale_pid — локальная запись B НЕ должна уйти в сеть
    let _ = h.drain_net_transcribes();
    h.ui_tx.send(UiEvent::Menu(MenuCmd::RetryPendingOnline(stale_pid))).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(h.drain_net_transcribes().is_empty(), "устаревшая команда трея не должна отправлять запись B в облако");
}

#[test]
fn esc_deterministically_beats_ready_transcribed_result() {
    let cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    let h = Harness::start("esc_race", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));

    for _ in 0..24 {
        let id = h.record_speech(HotkeyId::Dictate);
        assert_eq!(h.recv_local_transcribe().0, id);
        // Оба события кладём одновременно до просыпания select! — Esc обязан побеждать в 24 из 24 прогонов
        h.hook_tx.send(HookEvent { id: HotkeyId::Cancel, pressed: true, at: Instant::now() }).unwrap();
        h.local_ev_tx
            .send(LocalEvent::Transcribed {
                id,
                result: Ok(Harness::ok_local_answer("не должно вставиться")),
                started_at: Instant::now(),
            })
            .unwrap();
        h.wait_status(Status::Ready);
    }
    std::thread::sleep(Duration::from_millis(50));
    assert!(h.pastes.lock().unwrap().is_empty(), "Esc не должен проигрывать готовому результату");
}

#[test]
fn broken_config_blocks_implicit_cloud_dictation_until_mode_chosen() {
    let cfg = cfg_with(RecognitionMode::Online, Engine::Codex, None);
    let mut h = Harness::start_ex("broken_cfg", cfg, true, |_| {});
    // Попытка диктовать при сломанном config.json блокируется до явного выбора режима
    let now = Instant::now();
    h.hook_tx.send(HookEvent { id: HotkeyId::Dictate, pressed: true, at: now }).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert!(h.audio_cmd_rx.try_recv().is_err(), "запись не должна стартовать в облако при битом конфиге");
    assert!(h.drain_net_transcribes().is_empty());

    // После явного выбора «Онлайн» блокировка снимается
    h.ui_tx.send(UiEvent::Menu(MenuCmd::SelectRecognitionMode(RecognitionMode::Online))).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    let id = h.record_speech(HotkeyId::Dictate);
    assert_eq!(h.recv_net_transcribe(), id);
}

#[test]
fn finalizing_phase_accepts_esc_and_blocks_second_dictation() {
    let cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    let h = Harness::start("finalizing", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));

    let now = Instant::now();
    h.hook_tx.send(HookEvent { id: HotkeyId::Dictate, pressed: true, at: now }).unwrap();
    let id = loop {
        if let AudioCmd::Start { id } = h.audio_cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            break id;
        }
    };
    // Отпускаем клавишу, но AudioEvent::Finished ещё не пришёл (фаза Finalizing)
    h.hook_tx
        .send(HookEvent { id: HotkeyId::Dictate, pressed: false, at: now + Duration::from_millis(300) })
        .unwrap();
    loop {
        if let AudioCmd::Stop { id: sid, .. } = h.audio_cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            if sid == id {
                break;
            }
        }
    }
    // Вторая диктовка в фазе Finalizing запрещена
    h.hook_tx
        .send(HookEvent { id: HotkeyId::OnlineDictate, pressed: true, at: now + Duration::from_millis(350) })
        .unwrap();
    std::thread::sleep(Duration::from_millis(40));
    assert!(h.audio_cmd_rx.try_recv().is_err(), "во время Finalizing вторая запись не должна начинаться");

    // Esc в фазе Finalizing отменяет операцию; пришедший позже AudioEvent::Finished игнорируется
    h.hook_tx
        .send(HookEvent { id: HotkeyId::Cancel, pressed: true, at: now + Duration::from_millis(380) })
        .unwrap();
    loop {
        if let AudioCmd::Cancel { id: cid } = h.audio_cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            if cid == id {
                break;
            }
        }
    }
    let wav = dsp::wav(&[1000i16; 1600], 16_000);
    h.audio_tx
        .send(AudioEvent::Finished {
            id,
            processed: Processed { wav, total_ms: 300, sent_ms: 300, speech_ms: 200 },
            encode_ms: 1,
            device_lost: false,
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert!(!h.drain_local_cmds().contains(&"transcribe".to_string()));
}

#[test]
fn keep_loaded_false_unloads_after_esc_during_recording() {
    let mut cfg = cfg_with(RecognitionMode::Local, Engine::OpenRouter, None);
    cfg.local.keep_loaded = false;
    let h = Harness::start("unload_on_esc", cfg);
    // Модель установлена, но ещё выгружена
    let gpu = GpuInfo {
        id: "uuid-gpu0".into(),
        name: "Vulkan0".into(),
        description: "Test Vulkan GPU".into(),
        discrete: true,
        memory_total_mb: 16384,
    };
    h.local_ev_tx
        .send(LocalEvent::Snapshot(LocalSnapshot {
            installed_runtime: true,
            installed_model: true,
            install: InstallState::Idle,
            runtime: RuntimeState::Unloaded,
            devices: vec![gpu.clone()],
            load_error: None,
            restart_needed: false,
        }))
        .unwrap();
    std::thread::sleep(Duration::from_millis(40));
    h.drain_local_cmds();

    // Нажимаем клавишу → стартует прогрев (Load), но пользователь жмёт Esc до отпускания
    let now = Instant::now();
    h.hook_tx.send(HookEvent { id: HotkeyId::Dictate, pressed: true, at: now }).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    assert!(h.drain_local_cmds().contains(&"load".to_string()));

    h.hook_tx.send(HookEvent { id: HotkeyId::Cancel, pressed: true, at: now + Duration::from_millis(50) }).unwrap();
    std::thread::sleep(Duration::from_millis(40));
    // Прогрев доиграл и сообщил Loaded — при keep_loaded=false контроллер обязан сразу выгрузить модель
    h.local_ev_tx
        .send(LocalEvent::Snapshot(LocalSnapshot {
            installed_runtime: true,
            installed_model: true,
            install: InstallState::Idle,
            runtime: RuntimeState::Loaded {
                device_id: gpu.id.clone(),
                device_name: gpu.description.clone(),
                vram_used_mb: Some(314),
                load_ms: 400,
            },
            devices: vec![gpu],
            load_error: None,
            restart_needed: false,
        }))
        .unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert!(
        h.drain_local_cmds().contains(&"unload".to_string()),
        "при keep_loaded=false модель не должна оставаться в VRAM после отмены записи"
    );
}

#[test]
fn tray_selecting_online_model_in_local_mode_never_switches_to_online() {
    let cfg = cfg_with(RecognitionMode::Local, Engine::OpenRouter, None);
    let h = Harness::start("tray_no_switch", cfg);
    h.send_local_ready();
    std::thread::sleep(Duration::from_millis(40));

    h.ui_tx.send(UiEvent::Menu(MenuCmd::SelectEngine(Engine::Codex))).unwrap();
    h.ui_tx.send(UiEvent::Menu(MenuCmd::SelectModel(1))).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        h.ui_state.lock().unwrap().recognition_mode,
        RecognitionMode::Local,
        "выбор онлайн-движка или модели не должен тайно переводить из «На компьютере» в «Онлайн»"
    );
}

#[test]
fn matcher_preserves_active_online_binding_when_leaving_hybrid_mid_hold() {
    use verba::hotkey::binding::{MOD_CTRL, MOD_SHIFT};
    use verba::hotkey::hook::Matcher;

    let m = Matcher::new();
    let mut cfg = cfg_with(RecognitionMode::Hybrid, Engine::Codex, Some("ctrl+shift+space"));
    let b = cfg.validate().unwrap();
    let online_b = b.online_dictate.unwrap();
    m.set_bindings_preserving(&b, true, None);
    assert_eq!(m.on_key(0x20, true, |_| MOD_CTRL | MOD_SHIFT), (true, Some((HotkeyId::OnlineDictate, true))));

    // Выход из Гибрида во время активного удержания сохраняет online_b, пока запись идёт
    m.set_bindings_preserving(&b, false, Some(online_b));
    assert_eq!(
        m.on_key(0x20, false, |_| MOD_CTRL | MOD_SHIFT),
        (true, Some((HotkeyId::OnlineDictate, false))),
        "отпускание обязано дойти до контроллера"
    );

    // После остановки записи сохранённое сочетание снимается — следующее нажатие уже не перехватывается
    m.set_bindings_preserving(&b, false, None);
    assert_eq!(m.on_key(0x20, true, |_| MOD_CTRL | MOD_SHIFT), (false, None));
}
