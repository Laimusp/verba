//! Снимки окна настроек (T-006) — без окна на экране: своя платформа Slint рисует программно в память тем же
//! отрисовщиком и теми же шрифтами системы, что и окно Verba.
//!
//! ```text
//! cargo run --example ui_shots -- <папка> [--scale 1.5]
//! ```
//! В папке: `<тема>-<страница>.png` — тема dark/light, страницы «Распознавание», «Хоткеи», «Вставка», «Общее».
//! Данные окна — выдуманные (ключ, прокси, модели), не из config.json.

mod ui {
    slint::include_modules!();
}

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, ModelRc, PlatformError, SharedString, VecModel};

const PAGES: [(i32, &str); 4] = [(0, "recognition"), (1, "hotkeys"), (2, "paste"), (4, "general")];

thread_local! {
    /// окно, которое платформа отдала последнему созданному компоненту
    static LAST: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

struct Headless;

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        LAST.with(|l| *l.borrow_mut() = Some(w.clone()));
        Ok(w)
    }
}

fn strings(v: &[&str]) -> ModelRc<SharedString> {
    ModelRc::from(Rc::new(VecModel::from(v.iter().map(|s| SharedString::from(*s)).collect::<Vec<_>>())))
}

fn line(state: i32, text: &str) -> ui::Line {
    ui::Line { state, text: text.into() }
}

/// Окно в том виде, в каком его видит владелец: ключ есть, две модели, прокси проверен.
fn view() -> ui::View {
    let models = vec![
        ui::ModelRow { id: "openai/gpt-4o-mini-transcribe".into(), name: "GPT-4o mini Transcribe".into(), active: true },
        ui::ModelRow { id: "openai/whisper-large-v3-turbo".into(), name: "Whisper Large v3 Turbo".into(), active: false },
    ];
    let hk = |title: &str, hint: &str, label: &str, clearable: bool| ui::HotkeyRow {
        title: title.into(),
        hint: hint.into(),
        label: label.into(),
        capturing: false,
        warn: SharedString::new(),
        clearable,
    };
    let hotkeys = vec![
        hk("Говорить", "Локально · держи и говори", "Ctrl+Space", false),
        hk("Разовый онлайн", "Только в режиме «Гибрид»", "Ctrl+Shift+Space", true),
        hk("Пауза", "Хоткеи диктовки уходят в приложения", "Ctrl+Alt+P", false),
        hk("Вставить последнее", "Не распозналось — повторит тем же путём", "Ctrl+Alt+V", false),
        hk("Отмена", "Во время записи и распознавания", "Esc", false),
    ];
    ui::View {
        dictate_label: "Ctrl+Space".into(),
        recognition_mode: 2,
        mode_summary: SharedString::new(),
        hybrid_online_dest: "Один раз через OpenRouter".into(),
        local_installed: true,
        local_loaded: true,
        local_can_load: true,
        local_status: line(2, "Загружена · 314 МиБ видеопамяти"),
        local_devices: strings(&["Авто (NVIDIA GeForce RTX)", "NVIDIA GeForce RTX (16 ГБ)"]),
        local_device: 0,
        local_keep_loaded: true,
        local_idle_unload_idx: 0,
        online_hotkey_label: "Ctrl+Shift+Space".into(),
        online_hotkey_set: true,
        key_mask: "sk-or-v1-…cdef".into(),
        key_line: line(2, "Ключ принят · баланс $4,12"),
        models: ModelRc::from(Rc::new(VecModel::from(models))),
        catalog: strings(&["openai/whisper-1"]),
        proxy: "SOCKS5 1.2.3.4:1080 · с логином".into(),
        proxy_line: line(2, "Прокси отвечает: 180 мс"),
        hotkeys: ModelRc::from(Rc::new(VecModel::from(hotkeys))),
        hold_ms: 300,
        remember_field: true,
        trailing_space: true,
        restore_clipboard: true,
        games: strings(&["cs2.exe"]),
        devices: strings(&["Как в Windows", "Микрофон (USB Audio)"]),
        keep_open: false,
        snd_pause: true,
        snd_err: true,
        autostart: true,
        version: env!("CARGO_PKG_VERSION").into(),
        ..Default::default()
    }
}

fn view_pending() -> ui::View {
    let mut v = view();
    v.pending_visible = true;
    v.pending_id = "1".into();
    v.pending_title = "Запись не распознана".into();
    v.pending_hint = "GigaAM-Dev не установлена · Запись осталась на компьютере".into();
    v.pending_can_local = false;
    v.pending_can_online = true;
    v.pending_online_label = "Через OpenRouter".into();
    v.local_installed = false;
    v.local_loaded = false;
    v.local_can_load = false;
    v.local_status = line(1, "Не установлена · скачать около 273 МБ");
    v.online_hotkey_set = false;
    v.online_hotkey_label = "Не задана".into();
    v
}

fn view_downloading() -> ui::View {
    let mut v = view();
    v.recognition_mode = 0;
    v.mode_summary = "GigaAM-Dev · Звук остаётся на компьютере".into();
    v.local_installed = false;
    v.local_loaded = false;
    v.local_can_load = false;
    v.local_installing = true;
    v.local_install_percent = 62;
    v.local_install_detail = "2 из 2 · Скачиваю GigaAM-Dev Q8_0 · 158 / 255 МБ (62 %)".into();
    v.local_status = line(1, "Идёт скачивание…");
    v
}

fn view_no_gpu() -> ui::View {
    let mut v = view();
    v.recognition_mode = 0;
    v.mode_summary = "GigaAM-Dev · Звук остаётся на компьютере".into();
    v.local_installed = true;
    v.local_loaded = false;
    v.local_can_load = false;
    v.local_devices = strings(&[]);
    v.local_status = line(3, "Видеокарта с поддержкой Vulkan не найдена — работа на CPU отключена");
    v
}

fn save_png(path: &Path, rgba: &[u8], w: u32, h: u32) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(rgba).map_err(|e| e.to_string())
}

fn shot_view(
    dir: &Path,
    scale: f32,
    dark: bool,
    page: i32,
    page_name: &str,
    v: ui::View,
    scroll_bottom: bool,
) -> Result<PathBuf, String> {
    let win = ui::SettingsWindow::new().map_err(|e| e.to_string())?;
    let mw = LAST.with(|l| l.borrow().clone()).ok_or("платформа не отдала окно")?;
    mw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    let (w, h) = ((760.0 * scale).round() as u32, (580.0 * scale).round() as u32);
    win.window().set_size(slint::PhysicalSize::new(w, h));
    win.global::<ui::Theme>().set_scheme(if dark { 1 } else { 2 });
    let size = 64;
    let logo = verba::icons::render_app(size);
    win.set_logo(slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(&logo, size, size)));
    win.set_view(v);
    win.invoke_show_page(page);
    win.show().map_err(|e| e.to_string())?;
    slint::platform::update_timers_and_animations();
    if scroll_bottom {
        for _ in 0..30 {
            mw.dispatch_event(WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(500.0, 300.0),
                delta_x: 0.0,
                delta_y: -120.0,
            });
            slint::platform::update_timers_and_animations();
        }
    }
    let snap = win.window().take_snapshot().map_err(|e| e.to_string())?;
    let path = dir.join(format!("{}-{page_name}.png", if dark { "dark" } else { "light" }));
    save_png(&path, snap.as_bytes(), snap.width(), snap.height())?;
    win.hide().map_err(|e| e.to_string())?;
    Ok(path)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut dir = None;
    let mut scale = 1.0f32;
    let mut extra = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--scale" => scale = args.next().and_then(|v| v.parse().ok()).unwrap_or(1.0),
            "--extra" => extra = true,
            _ => dir = Some(PathBuf::from(a)),
        }
    }
    let Some(dir) = dir else {
        eprintln!("cargo run --example ui_shots -- <папка> [--scale 1.5] [--extra]");
        std::process::exit(2);
    };
    std::fs::create_dir_all(&dir).expect("папка снимков");
    slint::platform::set_platform(Box::new(Headless)).expect("платформа Slint");
    let mut failed = false;
    for dark in [true, false] {
        for (page, name) in PAGES {
            match shot_view(&dir, scale, dark, page, name, view(), false) {
                Ok(p) => println!("{}", p.display()),
                Err(e) => {
                    println!("НЕТ {name}: {e}");
                    failed = true;
                }
            }
        }
        if extra {
            let extras = [
                ("pending", view_pending(), false),
                ("downloading", view_downloading(), false),
                ("no-gpu", view_no_gpu(), false),
                ("scroll-bottom", view(), true),
            ];
            for (name, v, scroll) in extras {
                match shot_view(&dir, scale, dark, 0, name, v, scroll) {
                    Ok(p) => println!("{}", p.display()),
                    Err(e) => {
                        println!("НЕТ {name}: {e}");
                        failed = true;
                    }
                }
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}
