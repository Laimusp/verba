//! Локальная диктовка через общий процесс Vulkan. Сеть используется только при явной установке весов.
pub(crate) mod client;
pub(crate) mod wav;
pub mod install;
pub mod service;
pub mod spec;

pub use install::{InstallError, InstallProgress, InstallProxy, InstallStage};
pub use service::{
    GpuInfo, InstallState, LocalAnswer, LocalCheckReport, LocalCmd, LocalEvent, LocalFailure, LocalService, LocalSnapshot,
    RuntimeState,
};
pub use spec::{InstallSources, MODEL_BYTES, MODEL_FILENAME, MODEL_NAME, MODEL_SHA256, MODEL_URL, RUNTIME_VERSION};
