//! Локальное распознавание: GigaAM-Dev Q8_0 через transcribe.cpp 0.6.0 Vulkan.
//!
//! Всё работает в этом же процессе через динамически загружаемую `transcribe.dll` —
//! без Python, без установки Handy и без лишних DLL рядом с `Verba.exe`.
//! Движок и модель скачиваются по кнопке «Скачать» в `%LOCALAPPDATA%\Verba\local`
//! с проверкой SHA-256 и ABI-контракта.
//!
//! Строго Vulkan: никакого скрытого отката на CPU или в сеть. Нет видеокарты Vulkan
//! или выбранная карта пропала — честная ошибка словами «что не так → что сделать».

pub mod ffi;
pub mod install;
pub mod service;
pub mod spec;

pub use install::{InstallError, InstallProgress, InstallProxy, InstallStage};
pub use service::{
    GpuInfo, InstallState, LocalAnswer, LocalCheckReport, LocalCmd, LocalEvent, LocalFailure, LocalService, LocalSnapshot,
    RuntimeState,
};
pub use spec::{InstallSources, MODEL_BYTES, MODEL_FILENAME, MODEL_NAME, MODEL_SHA256, MODEL_URL, RUNTIME_VERSION};
