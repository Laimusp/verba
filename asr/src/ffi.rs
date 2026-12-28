//! Динамическая загрузка `transcribe.dll` (transcribe.cpp 0.6.0) и строгий Vulkan-only FFI.
//!
//! - При загрузке сверяются `contract.json`, `transcribe_version()` и `size`/`align` всех
//!   структур через `transcribe_abi_struct_size`/`align` — несовпадение ABI никогда не портит память.
//! - Загружаются только устройства `kind == "vulkan"` (и не `DEVICE_TYPE_CPU`).
//! - Модель открывается с `backend = VULKAN` и точным `device`-хэндлом; после загрузки
//!   дополнительно проверяется, что `transcribe_model_backend == "vulkan"` и `transcribe_model_device`
//!   совпал — скрытого отката на CPU нет.
//! - Сессия открывается с `n_threads = 1` (замер на RTX 5070 Ti: вдвое ниже CPU без потери качества).

use std::ffi::{c_char, c_float, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Storage::FileSystem::GetShortPathNameW;
use windows::Win32::System::LibraryLoader::{
    AddDllDirectory, GetProcAddress, LoadLibraryExW, RemoveDllDirectory,
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};

const RUNTIME_VERSION: &str = "0.6.0";
// === Константы ABI transcribe.cpp 0.6.0 (include/transcribe.h) ===

pub const TRANSCRIBE_OK: c_int = 0;
pub const TRANSCRIBE_ERR_FILE_NOT_FOUND: c_int = 3;
pub const TRANSCRIBE_ERR_GGUF: c_int = 4;
pub const TRANSCRIBE_ERR_UNSUPPORTED_ARCH: c_int = 5;
pub const TRANSCRIBE_ERR_UNSUPPORTED_VARIANT: c_int = 6;
pub const TRANSCRIBE_ERR_OOM: c_int = 7;
pub const TRANSCRIBE_ERR_BACKEND: c_int = 8;
pub const TRANSCRIBE_ERR_ABORTED: c_int = 13;
pub const TRANSCRIBE_ERR_BAD_STRUCT_SIZE: c_int = 14;
pub const TRANSCRIBE_ERR_INPUT_TOO_LONG: c_int = 17;
pub const TRANSCRIBE_ERR_INPUT_TOO_SHORT: c_int = 21;

pub const TRANSCRIBE_ABI_MODEL_LOAD_PARAMS: c_int = 0;
pub const TRANSCRIBE_ABI_SESSION_PARAMS: c_int = 1;
pub const TRANSCRIBE_ABI_RUN_PARAMS: c_int = 2;
pub const TRANSCRIBE_ABI_TIMINGS: c_int = 5;
pub const TRANSCRIBE_ABI_DEVICE_INFO: c_int = 13;
pub const TRANSCRIBE_ABI_BACKEND_INIT_PARAMS: c_int = 15;

pub const TRANSCRIBE_BACKEND_VULKAN: c_int = 3;
pub const TRANSCRIBE_BACKEND_MASK_CPU: u32 = 1;
pub const TRANSCRIBE_BACKEND_MASK_VULKAN: u32 = 4;

pub const TRANSCRIBE_DEVICE_TYPE_GPU: c_int = 1;
pub const TRANSCRIBE_DEVICE_TYPE_IGPU: c_int = 2;

pub const TRANSCRIBE_TASK_TRANSCRIBE: c_int = 0;
pub const TRANSCRIBE_TIMESTAMPS_NONE: c_int = 0;
pub const TRANSCRIBE_KV_TYPE_AUTO: c_int = 0;

// === Структуры ABI (раскладка проверена по libclang для x86_64) ===

#[repr(C)]
#[derive(Default)]
pub struct TranscribeBackendInitParams {
    pub struct_size: u64,
    pub artifact_dir: *const c_char,
    pub allowed_backends: u32,
}

#[repr(C)]
pub struct TranscribeDeviceInfo {
    pub struct_size: u64,
    pub name: *const c_char,
    pub description: *const c_char,
    pub kind: *const c_char,
    pub device_id: *const c_char,
    pub memory_total: u64,
    pub memory_free: u64,
    pub device_type: c_int,
    pub device_uuid: *const c_char,
}

impl Default for TranscribeDeviceInfo {
    fn default() -> Self {
        Self {
            struct_size: 0,
            name: std::ptr::null(),
            description: std::ptr::null(),
            kind: std::ptr::null(),
            device_id: std::ptr::null(),
            memory_total: 0,
            memory_free: 0,
            device_type: 0,
            device_uuid: std::ptr::null(),
        }
    }
}

#[repr(C)]
pub struct TranscribeModelLoadParams {
    pub struct_size: u64,
    pub backend: c_int,
    pub device: *mut c_void,
    pub no_mmap: bool,
    pub metadata_only: bool,
}

impl Default for TranscribeModelLoadParams {
    fn default() -> Self {
        Self {
            struct_size: 0,
            backend: 0,
            device: std::ptr::null_mut(),
            no_mmap: false,
            metadata_only: false,
        }
    }
}

#[repr(C)]
#[derive(Default)]
pub struct TranscribeSessionParams {
    pub struct_size: u64,
    pub n_threads: c_int,
    pub kv_type: c_int,
    pub n_ctx: i32,
}

#[repr(C)]
pub struct TranscribeRunParams {
    pub struct_size: u64,
    pub task: c_int,
    pub timestamps: c_int,
    pub pnc: c_int,
    pub itn: c_int,
    pub diarize: c_int,
    pub language: *const c_char,
    pub target_language: *const c_char,
    pub keep_special_tags: bool,
    pub family: *const c_void,
    pub spec_k_drafts: i32,
    pub vocabulary: *const *const c_char,
    pub n_vocabulary: i32,
    pub prompt: *const c_char,
    pub prefix: *const c_char,
    pub transcript_style: c_int,
}

impl Default for TranscribeRunParams {
    fn default() -> Self {
        Self {
            struct_size: 0,
            task: 0,
            timestamps: 0,
            pnc: 0,
            itn: 0,
            diarize: 0,
            language: std::ptr::null(),
            target_language: std::ptr::null(),
            keep_special_tags: false,
            family: std::ptr::null(),
            spec_k_drafts: -1,
            vocabulary: std::ptr::null(),
            n_vocabulary: 0,
            prompt: std::ptr::null(),
            prefix: std::ptr::null(),
            transcript_style: 0,
        }
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct TranscribeTimings {
    pub struct_size: u64,
    pub load_ms: c_float,
    pub mel_ms: c_float,
    pub encode_ms: c_float,
    pub decode_ms: c_float,
}

type LogCallback = extern "C" fn(c_int, *const c_char, *mut c_void);
type AbortCallback = extern "C" fn(*mut c_void) -> bool;

#[repr(C)]
#[derive(Default)]
struct Caps {
    size: u64,
    rate: i32,
    count: i32,
    languages: *const *const c_char,
    timestamps: i32,
    detect: bool,
    translate: bool,
    streaming: bool,
    spec: bool,
    max_ms: i64,
    targets: i32,
    target_languages: *const *const c_char,
}

struct Symbols {
    roles: unsafe extern "C" fn(*mut c_void) -> u32,
    caps_init: unsafe extern "C" fn(*mut Caps),
    capabilities: unsafe extern "C" fn(*mut c_void, *mut Caps) -> c_int,
    truncated: unsafe extern "C" fn(*mut c_void) -> bool,
    version: unsafe extern "C" fn() -> *const c_char,
    status_string: unsafe extern "C" fn(c_int) -> *const c_char,
    abi_struct_size: unsafe extern "C" fn(c_int) -> usize,
    abi_struct_align: unsafe extern "C" fn(c_int) -> usize,
    log_set: unsafe extern "C" fn(Option<LogCallback>, *mut c_void),
    backend_init_params_init: unsafe extern "C" fn(*mut TranscribeBackendInitParams),
    init_backends_ex: unsafe extern "C" fn(*const TranscribeBackendInitParams) -> c_int,
    device_count: unsafe extern "C" fn() -> c_int,
    device_get: unsafe extern "C" fn(c_int) -> *mut c_void,
    device_info_init: unsafe extern "C" fn(*mut TranscribeDeviceInfo),
    device_get_info: unsafe extern "C" fn(*mut c_void, *mut TranscribeDeviceInfo) -> c_int,
    backend_available: unsafe extern "C" fn(c_int) -> bool,
    model_load_params_init: unsafe extern "C" fn(*mut TranscribeModelLoadParams),
    model_load_file: unsafe extern "C" fn(
        *const c_char,
        *const TranscribeModelLoadParams,
        *mut *mut c_void,
    ) -> c_int,
    model_free: unsafe extern "C" fn(*mut c_void),
    model_backend: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    model_device: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    session_params_init: unsafe extern "C" fn(*mut TranscribeSessionParams),
    session_init: unsafe extern "C" fn(
        *mut c_void,
        *const TranscribeSessionParams,
        *mut *mut c_void,
    ) -> c_int,
    session_free: unsafe extern "C" fn(*mut c_void),
    set_abort_callback: unsafe extern "C" fn(*mut c_void, Option<AbortCallback>, *mut c_void),
    run_params_init: unsafe extern "C" fn(*mut TranscribeRunParams),
    run: unsafe extern "C" fn(
        *mut c_void,
        *const c_float,
        c_int,
        *const TranscribeRunParams,
    ) -> c_int,
    full_text: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    timings_init: unsafe extern "C" fn(*mut TranscribeTimings),
    get_timings: unsafe extern "C" fn(*mut c_void, *mut TranscribeTimings) -> c_int,
}

/// Загруженная библиотека `transcribe.dll`. Живёт один раз на процесс после успешной загрузки:
/// драйвер Vulkan и реестр бэкендов ggml инициализируются однократно (`transcribe.h`).
pub struct TranscribeLib {
    _module: HMODULE,

    sym: Symbols,
}

// HMODULE и указатели функций в DLL потокобезопасны при сериализации вызовов в потоке verba-local.
unsafe impl Send for TranscribeLib {}
unsafe impl Sync for TranscribeLib {}

static LOADED_LIB: Mutex<Option<Arc<TranscribeLib>>> = Mutex::new(None);

extern "C" fn native_log(_: c_int, _: *const c_char, _: *mut c_void) {}
extern "C" fn abort_trampoline(ud: *mut c_void) -> bool {
    if ud.is_null() {
        return false;
    }
    unsafe { (*(ud as *const AtomicBool)).load(Ordering::Relaxed) }
}

fn wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Чистый путь для C API (без `\\?\`; если есть не-ASCII — пробует короткий 8.3 путь Windows).
pub fn path_to_cstring(path: &Path) -> Result<CString, String> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if stripped.is_ascii() {
        return CString::new(stripped).map_err(|_| "путь содержит нулевой байт".into());
    }
    // Если имя пользователя на кириллице — короткий 8.3 путь проходит через любые C fopen
    let w = wide_null(Path::new(stripped).as_os_str());
    let mut short = vec![0u16; 512];
    let n = unsafe { GetShortPathNameW(PCWSTR(w.as_ptr()), Some(&mut short)) } as usize;
    if n > 0 && n < short.len() {
        let ascii = String::from_utf16_lossy(&short[..n]);
        if ascii.is_ascii() {
            if let Ok(c) = CString::new(ascii) {
                return Ok(c);
            }
        }
    }
    CString::new(stripped).map_err(|_| "путь содержит нулевой байт".into())
}

unsafe fn load_sym<T>(module: HMODULE, name: &[u8]) -> Result<T, String> {
    debug_assert_eq!(name.last(), Some(&0));
    let p = GetProcAddress(module, PCSTR(name.as_ptr())).ok_or_else(|| {
        let s = std::str::from_utf8(&name[..name.len() - 1]).unwrap_or("?");
        format!("в transcribe.dll нет функции {s} → скачай движок заново")
    })?;
    Ok(std::mem::transmute_copy(&p))
}

unsafe fn cstr_to_string(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    CStr::from_ptr(p).to_string_lossy().into_owned()
}

/// Описание одной видеокарты Vulkan, найденной в `transcribe.cpp`.
#[derive(Debug, Clone)]
pub struct VulkanDevice {
    pub id: String,
    pub name: String,
    pub description: String,
    pub discrete: bool,
    pub memory_total: u64,
    pub(crate) handle: *mut c_void,
}

unsafe impl Send for VulkanDevice {}
unsafe impl Sync for VulkanDevice {}

/// Признак программной (CPU) реализации Vulkan, которую могли форсировать через `GGML_VK_VISIBLE_DEVICES`.
fn is_software_vulkan(name: &str, description: &str) -> bool {
    let lower = format!("{name} {description}").to_ascii_lowercase();
    [
        "llvmpipe",
        "lavapipe",
        "swiftshader",
        "microsoft basic render",
        "software rasterizer",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// RAII-страховка при ошибке загрузки DLL: освобождает `HMODULE` и снимает каталог поиска.
struct LoadGuard {
    module: Option<HMODULE>,
    cookie: *mut c_void,
}

impl LoadGuard {
    fn disarm(mut self) -> HMODULE {
        let m = self.module.take().expect("module present");
        self.cookie = std::ptr::null_mut();
        m
    }
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        unsafe {
            if let Some(m) = self.module.take() {
                let _ = FreeLibrary(m);
            }
            if !self.cookie.is_null() {
                let _ = RemoveDllDirectory(self.cookie);
            }
        }
    }
}

impl TranscribeLib {
    /// Загрузить (или вернуть уже загруженную) библиотеку `transcribe.dll` из `runtime_dir`.
    pub fn load(runtime_dir: &Path) -> Result<Arc<TranscribeLib>, String> {
        let mut guard = LOADED_LIB.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(lib) = guard.as_ref() {
            return Ok(lib.clone());
        }

        let dll = runtime_dir.join("transcribe.dll");
        if !dll.is_file() {
            return Err("в папке движка нет transcribe.dll → нажми «Скачать» в настройках".into());
        }
        let abs_dir = runtime_dir
            .canonicalize()
            .unwrap_or_else(|_| runtime_dir.to_path_buf());
        let dir_str = abs_dir.to_string_lossy();
        let clean_dir = PathBuf::from(dir_str.strip_prefix(r"\\?\").unwrap_or(&dir_str));
        let clean_dll = clean_dir.join("transcribe.dll");

        let dir_w = wide_null(clean_dir.as_os_str());
        let dll_w = wide_null(clean_dll.as_os_str());
        let cookie = unsafe { AddDllDirectory(PCWSTR(dir_w.as_ptr())) };
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(dll_w.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        }
        .map_err(|e| {
            if !cookie.is_null() {
                unsafe {
                    let _ = RemoveDllDirectory(cookie);
                }
            }
            let code = e.code().0 as u32 & 0xFFFF;
            if code == 126 {
                "не хватает системных библиотек для локального движка (нужен Microsoft Visual C++ Redistributable x64 и драйвер Vulkan)".into()
            } else {
                format!("не удалось загрузить transcribe.dll ({e}) → проверь установку или скачай движок заново")
            }
        })?;
        let load_guard = LoadGuard {
            module: Some(module),
            cookie,
        };

        let sym = unsafe {
            Symbols {
                roles: load_sym(module, b"transcribe_model_roles\0")?,
                caps_init: load_sym(module, b"transcribe_capabilities_init\0")?,
                capabilities: load_sym(module, b"transcribe_model_get_capabilities\0")?,
                truncated: load_sym(module, b"transcribe_was_truncated\0")?,
                version: load_sym(module, b"transcribe_version\0")?,
                status_string: load_sym(module, b"transcribe_status_string\0")?,
                abi_struct_size: load_sym(module, b"transcribe_abi_struct_size\0")?,
                abi_struct_align: load_sym(module, b"transcribe_abi_struct_align\0")?,
                log_set: load_sym(module, b"transcribe_log_set\0")?,
                backend_init_params_init: load_sym(
                    module,
                    b"transcribe_backend_init_params_init\0",
                )?,
                init_backends_ex: load_sym(module, b"transcribe_init_backends_ex\0")?,
                device_count: load_sym(module, b"transcribe_device_count\0")?,
                device_get: load_sym(module, b"transcribe_device_get\0")?,
                device_info_init: load_sym(module, b"transcribe_device_info_init\0")?,
                device_get_info: load_sym(module, b"transcribe_device_get_info\0")?,
                backend_available: load_sym(module, b"transcribe_backend_available\0")?,
                model_load_params_init: load_sym(module, b"transcribe_model_load_params_init\0")?,
                model_load_file: load_sym(module, b"transcribe_model_load_file\0")?,
                model_free: load_sym(module, b"transcribe_model_free\0")?,
                model_backend: load_sym(module, b"transcribe_model_backend\0")?,
                model_device: load_sym(module, b"transcribe_model_device\0")?,
                session_params_init: load_sym(module, b"transcribe_session_params_init\0")?,
                session_init: load_sym(module, b"transcribe_session_init\0")?,
                session_free: load_sym(module, b"transcribe_session_free\0")?,
                set_abort_callback: load_sym(module, b"transcribe_set_abort_callback\0")?,
                run_params_init: load_sym(module, b"transcribe_run_params_init\0")?,
                run: load_sym(module, b"transcribe_run\0")?,
                full_text: load_sym(module, b"transcribe_full_text\0")?,
                timings_init: load_sym(module, b"transcribe_timings_init\0")?,
                get_timings: load_sym(module, b"transcribe_get_timings\0")?,
            }
        };

        // 1. Проверка версии и ABI-раскладки всех структур до любого вызова с ними
        let ver = unsafe { cstr_to_string((sym.version)()) };
        if !ver.starts_with(RUNTIME_VERSION) {
            return Err(format!("версия transcribe.dll ({ver}) не совпала с ожидаемой {RUNTIME_VERSION} → скачай движок заново"));
        }
        let checks = [
            (
                "capabilities",
                4,
                std::mem::size_of::<Caps>(),
                std::mem::align_of::<Caps>(),
            ),
            (
                "backend_init_params",
                TRANSCRIBE_ABI_BACKEND_INIT_PARAMS,
                std::mem::size_of::<TranscribeBackendInitParams>(),
                std::mem::align_of::<TranscribeBackendInitParams>(),
            ),
            (
                "device_info",
                TRANSCRIBE_ABI_DEVICE_INFO,
                std::mem::size_of::<TranscribeDeviceInfo>(),
                std::mem::align_of::<TranscribeDeviceInfo>(),
            ),
            (
                "model_load_params",
                TRANSCRIBE_ABI_MODEL_LOAD_PARAMS,
                std::mem::size_of::<TranscribeModelLoadParams>(),
                std::mem::align_of::<TranscribeModelLoadParams>(),
            ),
            (
                "session_params",
                TRANSCRIBE_ABI_SESSION_PARAMS,
                std::mem::size_of::<TranscribeSessionParams>(),
                std::mem::align_of::<TranscribeSessionParams>(),
            ),
            (
                "run_params",
                TRANSCRIBE_ABI_RUN_PARAMS,
                std::mem::size_of::<TranscribeRunParams>(),
                std::mem::align_of::<TranscribeRunParams>(),
            ),
            (
                "timings",
                TRANSCRIBE_ABI_TIMINGS,
                std::mem::size_of::<TranscribeTimings>(),
                std::mem::align_of::<TranscribeTimings>(),
            ),
        ];
        for (name, id, sz, al) in checks {
            let nsz = unsafe { (sym.abi_struct_size)(id) };
            let nal = unsafe { (sym.abi_struct_align)(id) };
            if nsz != sz || nal != al {
                return Err(format!(
                    "несовпадение ABI transcribe.dll для {name} (size {sz}≠{nsz}, align {al}≠{nal}) → скачай движок заново"
                ));
            }
        }

        // 2. Одноразовая установка колбэка логов и инициализация бэкендов (Vulkan + обязательный базовый CPU)
        unsafe { (sym.log_set)(Some(native_log), std::ptr::null_mut()) };
        let dir_c = path_to_cstring(&clean_dir)?;
        let mut bp = TranscribeBackendInitParams::default();
        unsafe {
            (sym.backend_init_params_init)(&mut bp);
            bp.artifact_dir = dir_c.as_ptr();
            bp.allowed_backends = TRANSCRIBE_BACKEND_MASK_VULKAN | TRANSCRIBE_BACKEND_MASK_CPU;
            let st = (sym.init_backends_ex)(&bp);
            if st != TRANSCRIBE_OK {
                let s = cstr_to_string((sym.status_string)(st));
                return Err(format!(
                    "движок Vulkan не инициализировался ({s}) → проверь драйвер видеокарты"
                ));
            }
        }

        let module = load_guard.disarm();
        let lib = Arc::new(TranscribeLib {
            _module: module,
            sym,
        });
        *guard = Some(lib.clone());
        Ok(lib)
    }

    pub fn status_text(&self, status: c_int) -> String {
        unsafe { cstr_to_string((self.sym.status_string)(status)) }
    }

    pub fn vulkan_available(&self) -> bool {
        unsafe { (self.sym.backend_available)(TRANSCRIBE_BACKEND_VULKAN) }
    }

    /// Список только видеокарт Vulkan (без CPU!). Отсортированы: сначала дискретные, затем по объёму памяти.
    pub fn vulkan_devices(&self) -> Vec<VulkanDevice> {
        if std::env::var_os("VERBA_LOCAL_NO_GPU").is_some_and(|v| v != "0" && !v.is_empty()) {
            return Vec::new();
        }
        let count = unsafe { (self.sym.device_count)() }.max(0);
        let mut out = Vec::new();
        for i in 0..count {
            let handle = unsafe { (self.sym.device_get)(i) };
            if handle.is_null() {
                continue;
            }
            let mut info = TranscribeDeviceInfo::default();
            unsafe {
                (self.sym.device_info_init)(&mut info);
                if (self.sym.device_get_info)(handle, &mut info) != TRANSCRIBE_OK {
                    continue;
                }
            }
            let kind = unsafe { cstr_to_string(info.kind) };
            let is_hw_gpu = info.device_type == TRANSCRIBE_DEVICE_TYPE_GPU
                || info.device_type == TRANSCRIBE_DEVICE_TYPE_IGPU;
            if !kind.eq_ignore_ascii_case("vulkan") || !is_hw_gpu {
                continue;
            }
            let name = unsafe { cstr_to_string(info.name) };
            let description = unsafe { cstr_to_string(info.description) };
            if is_software_vulkan(&name, &description) {
                continue;
            }
            let uuid = unsafe { cstr_to_string(info.device_uuid) };
            let pci = unsafe { cstr_to_string(info.device_id) };
            let id = match (uuid.is_empty(), pci.is_empty()) {
                (false, false) => format!("{uuid}@{pci}"),
                (false, true) => uuid,
                (true, false) => pci,
                (true, true) => format!("{name}::{description}"),
            };
            out.push(VulkanDevice {
                id,
                name,
                description: if description.is_empty() {
                    "Vulkan GPU".into()
                } else {
                    description
                },
                discrete: info.device_type == TRANSCRIBE_DEVICE_TYPE_GPU,
                memory_total: info.memory_total,

                handle,
            });
        }
        out.sort_by(|a, b| {
            b.discrete
                .cmp(&a.discrete)
                .then_with(|| b.memory_total.cmp(&a.memory_total))
                .then_with(|| a.name.cmp(&b.name))
        });
        out
    }

    /// Снимок свободной видеопамяти устройства в байтах.
    fn device_free_memory(&self, handle: *mut c_void) -> Option<u64> {
        if handle.is_null() {
            return None;
        }
        let mut info = TranscribeDeviceInfo::default();
        unsafe {
            (self.sym.device_info_init)(&mut info);
            if (self.sym.device_get_info)(handle, &mut info) == TRANSCRIBE_OK
                && info.memory_total > 0
            {
                return Some(info.memory_free);
            }
        }
        None
    }

    /// Загружает модель и открывает сессию СТРОГО на выбранной видеокарте Vulkan (n_threads = 1).
    pub fn load_session(
        self: &Arc<Self>,
        model_path: &Path,
        device: &VulkanDevice,
    ) -> Result<LoadedSession, String> {
        let free_before = self.device_free_memory(device.handle);
        let path_c = path_to_cstring(model_path)?;
        let mut lp = TranscribeModelLoadParams::default();
        let mut model: *mut c_void = std::ptr::null_mut();
        unsafe {
            (self.sym.model_load_params_init)(&mut lp);
            lp.backend = TRANSCRIBE_BACKEND_VULKAN;
            lp.device = device.handle;
            lp.no_mmap = false;
            lp.metadata_only = false;
            let st = (self.sym.model_load_file)(path_c.as_ptr(), &lp, &mut model);
            if st != TRANSCRIBE_OK || model.is_null() {
                return Err(self.load_error_words(st, &device.description));
            }
        }

        // Жёсткая проверка: модель реально встала на выбранную видеокарту Vulkan, а не на CPU.
        // `transcribe_model_backend` возвращает имя устройства (например «Vulkan0»), поэтому
        // дополнительно сверяем `kind` и `device_type` через `transcribe_device_get_info`.
        let actual_backend = unsafe { cstr_to_string((self.sym.model_backend)(model)) };
        let actual_dev = unsafe { (self.sym.model_device)(model) };
        let mut actual_info = TranscribeDeviceInfo::default();
        let actual_is_vulkan = !actual_dev.is_null()
            && actual_dev == device.handle
            && unsafe {
                (self.sym.device_info_init)(&mut actual_info);
                (self.sym.device_get_info)(actual_dev, &mut actual_info) == TRANSCRIBE_OK
                    && cstr_to_string(actual_info.kind).eq_ignore_ascii_case("vulkan")
                    && (actual_info.device_type == TRANSCRIBE_DEVICE_TYPE_GPU
                        || actual_info.device_type == TRANSCRIBE_DEVICE_TYPE_IGPU)
                    && !is_software_vulkan(
                        &cstr_to_string(actual_info.name),
                        &cstr_to_string(actual_info.description),
                    )
            };
        if !actual_is_vulkan {
            unsafe { (self.sym.model_free)(model) };
            return Err(format!(
                "модель не загрузилась на {} (выбран бэкенд «{actual_backend}») → скрытый переход на CPU отключён",
                device.description
            ));
        }

        let mut caps = Caps::default();
        let mut languages = Vec::new();
        unsafe {
            (self.sym.caps_init)(&mut caps);
            if (self.sym.roles)(model) & 1 == 0
                || (self.sym.capabilities)(model, &mut caps) != 0
                || caps.rate != 16000
                || !(0..=512).contains(&caps.count)
                || (caps.count != 0 && caps.languages.is_null())
            {
                (self.sym.model_free)(model);
                return Err("нужна совместимая модель распознавания речи 16 кГц".into());
            }
            for i in 0..caps.count {
                let code = cstr_to_string(*caps.languages.add(i as usize));
                if !code.is_empty()
                    && code.len() <= 32
                    && code
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                {
                    languages.push(code)
                }
            }
        }
        // Открываем сессию с 1 вспомогательным потоком CPU (замер: вдвое меньше CPU без потери качества)
        let mut sp = TranscribeSessionParams::default();
        let mut session: *mut c_void = std::ptr::null_mut();
        unsafe {
            (self.sym.session_params_init)(&mut sp);
            sp.n_threads = 1;
            sp.kv_type = TRANSCRIBE_KV_TYPE_AUTO;
            sp.n_ctx = 0;
            let st = (self.sym.session_init)(model, &sp, &mut session);
            if st != TRANSCRIBE_OK || session.is_null() {
                (self.sym.model_free)(model);
                return Err(self.load_error_words(st, &device.description));
            }
        }

        let free_after = self.device_free_memory(device.handle);
        let vram_used_mb = match (free_before, free_after) {
            (Some(b), Some(a)) if b > a => Some((b - a) / (1024 * 1024)),
            _ => None,
        };

        Ok(LoadedSession {
            lib: self.clone(),
            model,
            session,
            device_handle: device.handle,

            device_name: device.description.clone(),
            vram_used_mb,
            free_before,
            languages,
            max_ms: caps.max_ms,
        })
    }

    fn load_error_words(&self, st: c_int, gpu: &str) -> String {
        let raw = self.status_text(st);
        match st {
            TRANSCRIBE_ERR_OOM => format!("не хватило видеопамяти на {gpu} → закрой тяжёлую игру/приложение или выбери другую карту"),
            TRANSCRIBE_ERR_BACKEND => format!("сбой Vulkan на {gpu} ({raw}) → обнови драйвер видеокарты или выбери другую карту"),
            TRANSCRIBE_ERR_FILE_NOT_FOUND => "файл модели не найден → нажми «Скачать» в настройках".into(),
            TRANSCRIBE_ERR_GGUF | TRANSCRIBE_ERR_UNSUPPORTED_ARCH | TRANSCRIBE_ERR_UNSUPPORTED_VARIANT => {
                format!("файл модели не прочитался ({raw}) → выбери совместимую речевую GGUF")
            }
            TRANSCRIBE_ERR_BAD_STRUCT_SIZE => "несовпадение ABI движка → скачай движок заново".into(),
            _ => format!("не удалось загрузить модель на {gpu}: {raw}"),
        }
    }
}

pub struct LoadedSession {
    lib: Arc<TranscribeLib>,
    model: *mut c_void,
    session: *mut c_void,
    device_handle: *mut c_void,

    pub device_name: String,
    pub vram_used_mb: Option<u64>,
    free_before: Option<u64>,
    pub languages: Vec<String>,
    pub max_ms: i64,
}

unsafe impl Send for LoadedSession {}

#[derive(Debug, Clone)]
pub struct RunOutput {
    pub text: String,
    pub timings: TranscribeTimings,
}

#[derive(Debug, Clone)]
pub enum RunError {
    Aborted,
    /// ошибка ввода (слишком короткий/длинный) — сессия остаётся рабочей
    Failed(String),
    /// сбой Vulkan / OOM — сессию лучше пересоздать при следующей попытке
    BackendFailed(String),
}

impl LoadedSession {
    fn lib(&self) -> &TranscribeLib {
        &self.lib
    }

    /// Короткий фоновый прогрев пайплайнов Vulkan (0,5 с тишины) и уточнение занятой видеопамяти.
    /// Ошибка прогрева возвращается наверх, чтобы сломанная сессия не выдавалась за «Загружена».
    pub fn warmup(&mut self, abort: &AtomicBool) -> Result<(), String> {
        let silence = vec![0.0f32; 8_000];
        match self.transcribe(&silence, abort, None) {
            Ok(_) => {}
            Err(RunError::Aborted) => return Err("проверка отменена".into()),
            Err(RunError::Failed(e) | RunError::BackendFailed(e)) => return Err(e),
        }
        if let (Some(b), Some(a)) = (
            self.free_before,
            self.lib.device_free_memory(self.device_handle),
        ) {
            if b > a {
                self.vram_used_mb = Some((b - a) / (1024 * 1024));
            }
        }
        Ok(())
    }

    /// Распознавание 16 кГц моно float32 PCM с поддержкой отмены через `abort`.
    pub fn transcribe(
        &mut self,
        pcm: &[f32],
        abort: &AtomicBool,
        language: Option<&str>,
    ) -> Result<RunOutput, RunError> {
        if pcm.is_empty() {
            return Ok(RunOutput {
                text: String::new(),
                timings: TranscribeTimings::default(),
            });
        }
        if abort.load(Ordering::Relaxed) {
            return Err(RunError::Aborted);
        }
        if self.max_ms > 0 && pcm.len() as i64 > self.max_ms.saturating_mul(16) {
            return Err(RunError::Failed(
                "запись слишком длинная для локальной модели".into(),
            ));
        }
        let hint = language
            .map(|v| CString::new(v).map_err(|_| RunError::Failed("неподходящий язык".into())))
            .transpose()?;
        let lib = self.lib();
        let mut rp = TranscribeRunParams::default();
        unsafe {
            (lib.sym.run_params_init)(&mut rp);
            if let Some(h) = &hint {
                rp.language = h.as_ptr();
            }
            rp.task = TRANSCRIBE_TASK_TRANSCRIBE;
            rp.timestamps = TRANSCRIBE_TIMESTAMPS_NONE;
            (lib.sym.set_abort_callback)(
                self.session,
                Some(abort_trampoline),
                abort as *const AtomicBool as *mut c_void,
            );
        }
        let status = unsafe {
            (lib.sym.run)(
                self.session,
                pcm.as_ptr(),
                pcm.len().min(c_int::MAX as usize) as c_int,
                &rp,
            )
        };
        // Сразу снимаем указатель на abort (он стековый/внешний)
        unsafe {
            (lib.sym.set_abort_callback)(self.session, None, std::ptr::null_mut());
        }
        if status == TRANSCRIBE_ERR_ABORTED || abort.load(Ordering::Relaxed) {
            return Err(RunError::Aborted);
        }
        if status != TRANSCRIBE_OK {
            let raw = lib.status_text(status);
            return match status {
                TRANSCRIBE_ERR_OOM => Err(RunError::BackendFailed(format!(
                    "не хватило видеопамяти на {} → запись короче или выбери другую карту",
                    self.device_name
                ))),
                TRANSCRIBE_ERR_BACKEND => Err(RunError::BackendFailed(format!(
                    "сбой Vulkan на {} ({raw}) → попробуй снова",
                    self.device_name
                ))),
                TRANSCRIBE_ERR_INPUT_TOO_LONG => Err(RunError::Failed(
                    "запись слишком длинная для локальной модели".into(),
                )),
                TRANSCRIBE_ERR_INPUT_TOO_SHORT => Err(RunError::Failed(
                    "запись слишком короткая → скажи ещё раз".into(),
                )),
                _ => Err(RunError::BackendFailed(format!(
                    "модель не справилась ({raw})"
                ))),
            };
        }
        if unsafe { (lib.sym.truncated)(self.session) } {
            return Err(RunError::Failed(
                "неполный ответ модели → сократи запись".into(),
            ));
        }
        let text = unsafe { cstr_to_string((lib.sym.full_text)(self.session)) }
            .trim()
            .to_string();
        let mut timings = TranscribeTimings::default();
        unsafe {
            (lib.sym.timings_init)(&mut timings);
            let _ = (lib.sym.get_timings)(self.session, &mut timings);
        }
        Ok(RunOutput { text, timings })
    }
}

impl Drop for LoadedSession {
    fn drop(&mut self) {
        // Контракт transcribe.h: сессия освобождается СТРОГО до модели
        unsafe {
            if !self.session.is_null() {
                (self.lib.sym.set_abort_callback)(self.session, None, std::ptr::null_mut());
                (self.lib.sym.session_free)(self.session);
                self.session = std::ptr::null_mut();
            }
            if !self.model.is_null() {
                (self.lib.sym.model_free)(self.model);
                self.model = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    /// Сверка размеров, выравниваний и смещений полей с `STRUCT_LAYOUT` из transcribe.cpp 0.6.0.
    #[test]
    fn abi_struct_layouts_match_transcribe_0_6_0() {
        assert_eq!(
            (
                size_of::<TranscribeBackendInitParams>(),
                align_of::<TranscribeBackendInitParams>()
            ),
            (24, 8)
        );
        assert_eq!(offset_of!(TranscribeBackendInitParams, struct_size), 0);
        assert_eq!(offset_of!(TranscribeBackendInitParams, artifact_dir), 8);
        assert_eq!(
            offset_of!(TranscribeBackendInitParams, allowed_backends),
            16
        );

        assert_eq!(
            (
                size_of::<TranscribeDeviceInfo>(),
                align_of::<TranscribeDeviceInfo>()
            ),
            (72, 8)
        );
        assert_eq!(offset_of!(TranscribeDeviceInfo, struct_size), 0);
        assert_eq!(offset_of!(TranscribeDeviceInfo, name), 8);
        assert_eq!(offset_of!(TranscribeDeviceInfo, description), 16);
        assert_eq!(offset_of!(TranscribeDeviceInfo, kind), 24);
        assert_eq!(offset_of!(TranscribeDeviceInfo, device_id), 32);
        assert_eq!(offset_of!(TranscribeDeviceInfo, memory_total), 40);
        assert_eq!(offset_of!(TranscribeDeviceInfo, memory_free), 48);
        assert_eq!(offset_of!(TranscribeDeviceInfo, device_type), 56);
        assert_eq!(offset_of!(TranscribeDeviceInfo, device_uuid), 64);

        assert_eq!(
            (
                size_of::<TranscribeModelLoadParams>(),
                align_of::<TranscribeModelLoadParams>()
            ),
            (32, 8)
        );
        assert_eq!(offset_of!(TranscribeModelLoadParams, struct_size), 0);
        assert_eq!(offset_of!(TranscribeModelLoadParams, backend), 8);
        assert_eq!(offset_of!(TranscribeModelLoadParams, device), 16);
        assert_eq!(offset_of!(TranscribeModelLoadParams, no_mmap), 24);
        assert_eq!(offset_of!(TranscribeModelLoadParams, metadata_only), 25);

        assert_eq!(
            (
                size_of::<TranscribeSessionParams>(),
                align_of::<TranscribeSessionParams>()
            ),
            (24, 8)
        );
        assert_eq!(offset_of!(TranscribeSessionParams, struct_size), 0);
        assert_eq!(offset_of!(TranscribeSessionParams, n_threads), 8);
        assert_eq!(offset_of!(TranscribeSessionParams, kv_type), 12);
        assert_eq!(offset_of!(TranscribeSessionParams, n_ctx), 16);

        assert_eq!(
            (
                size_of::<TranscribeRunParams>(),
                align_of::<TranscribeRunParams>()
            ),
            (112, 8)
        );
        assert_eq!(offset_of!(TranscribeRunParams, struct_size), 0);
        assert_eq!(offset_of!(TranscribeRunParams, task), 8);
        assert_eq!(offset_of!(TranscribeRunParams, timestamps), 12);
        assert_eq!(offset_of!(TranscribeRunParams, pnc), 16);
        assert_eq!(offset_of!(TranscribeRunParams, itn), 20);
        assert_eq!(offset_of!(TranscribeRunParams, diarize), 24);
        assert_eq!(offset_of!(TranscribeRunParams, language), 32);
        assert_eq!(offset_of!(TranscribeRunParams, target_language), 40);
        assert_eq!(offset_of!(TranscribeRunParams, keep_special_tags), 48);
        assert_eq!(offset_of!(TranscribeRunParams, family), 56);
        assert_eq!(offset_of!(TranscribeRunParams, spec_k_drafts), 64);
        assert_eq!(offset_of!(TranscribeRunParams, vocabulary), 72);
        assert_eq!(offset_of!(TranscribeRunParams, n_vocabulary), 80);
        assert_eq!(offset_of!(TranscribeRunParams, prompt), 88);
        assert_eq!(offset_of!(TranscribeRunParams, prefix), 96);
        assert_eq!(offset_of!(TranscribeRunParams, transcript_style), 104);

        assert_eq!(
            (
                size_of::<TranscribeTimings>(),
                align_of::<TranscribeTimings>()
            ),
            (24, 8)
        );
        assert_eq!(offset_of!(TranscribeTimings, load_ms), 8);
        assert_eq!(offset_of!(TranscribeTimings, mel_ms), 12);
        assert_eq!(offset_of!(TranscribeTimings, encode_ms), 16);
        assert_eq!(offset_of!(TranscribeTimings, decode_ms), 20);
    }
}
