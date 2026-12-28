//! Спецификация локального движка и модели: закреплённые адреса, SHA-256, лицензии и проверка целостности.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Paths;

/// Версия и ABI-хэш `transcribe.cpp` (handy-computer/transcribe.cpp v0.6.0, MIT).
pub const RUNTIME_VERSION: &str = "0.6.0";
pub const RUNTIME_HEADER_HASH: &str = "bbf5386cbd965136";
pub const RUNTIME_ARCHIVE_URL: &str =
    "https://github.com/handy-computer/transcribe.cpp/releases/download/v0.6.0/transcribe-native-0.6.0-windows-x86_64-cpu-vulkan.tar.gz";
pub const RUNTIME_ARCHIVE_SHA256: &str = "d30604227513b5b6545544940806379b5d4e2349efd47265d4db6611cdab453f";
pub const RUNTIME_ARCHIVE_BYTES: u64 = 18_044_508;
pub const RUNTIME_ARCHIVE_PREFIX: &str = "transcribe-native-windows-x86_64-cpu-vulkan/";

/// Обычная GigaAM-Dev Q8_0 (не 10K), закреплённая ревизия Hugging Face (MIT).
pub const MODEL_NAME: &str = "GigaAM-Dev Q8_0";
pub const MODEL_FILENAME: &str = "GigaAM-Dev-Q8_0.gguf";
pub const MODEL_URL: &str =
    "https://huggingface.co/alesha-pro/GigaAM-Dev-GGUF/resolve/102584fc3d286fb9bbfdffdec223141fe8000a2f/GigaAM-Dev-Q8_0.gguf";
pub const MODEL_SHA256: &str = "058bf20a7e3ad2184b25178aa4ec00fcaf6f7622d4563641521d0e98f6b7448b";
pub const MODEL_BYTES: u64 = 255_076_352;

/// Ключевые файлы движка, без которых Vulkan не запустится.
pub const CORE_RUNTIME_FILES: &[&str] = &[
    "contract.json",
    "transcribe.dll",
    "ggml.dll",
    "ggml-base.dll",
    "ggml-vulkan.dll",
    "licenses/LICENSE",
];

/// Откуда качать и с какими контрольными суммами сверять (тесты подменяют на локальный сервер).
#[derive(Debug, Clone)]
pub struct InstallSources {
    pub runtime_url: String,
    pub runtime_sha256: String,
    pub runtime_bytes: u64,
    pub model_url: String,
    pub model_sha256: String,
    pub model_bytes: u64,
}

impl Default for InstallSources {
    fn default() -> Self {
        Self {
            runtime_url: RUNTIME_ARCHIVE_URL.into(),
            runtime_sha256: RUNTIME_ARCHIVE_SHA256.into(),
            runtime_bytes: RUNTIME_ARCHIVE_BYTES,
            model_url: MODEL_URL.into(),
            model_sha256: MODEL_SHA256.into(),
            model_bytes: MODEL_BYTES,
        }
    }
}

/// `contract.json` внутри архива `transcribe-native`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RuntimeContract {
    pub version: String,
    pub header_hash: String,
    pub backends: Vec<String>,
    #[serde(default)]
    pub lane: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FileStamp {
    pub size: u64,
    pub sha256: String,
}

/// Отметка об успешной проверенной установке движка.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RuntimeManifest {
    pub version: String,
    pub header_hash: String,
    pub archive_sha256: String,
    pub files: BTreeMap<String, FileStamp>,
}

/// Отметка об успешной проверенной установке весов.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModelManifest {
    pub name: String,
    pub filename: String,
    pub sha256: String,
    pub size: u64,
    pub modified_secs: u64,
    pub license: String,
}

pub fn runtime_manifest_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(".verba-installed.json")
}

pub fn model_manifest_path(model_file: &Path) -> PathBuf {
    model_file.with_extension("manifest.json")
}

pub fn file_mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let f = File::open(path).map_err(|e| format!("не прочитать {}: {e}", path.display()))?;
    let mut reader = BufReader::with_capacity(256 * 1024, f);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("ошибка чтения {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Проверка `contract.json` движка на совпадение версии, ABI и наличие Vulkan.
pub fn verify_contract(runtime_dir: &Path) -> Result<RuntimeContract, String> {
    let path = runtime_dir.join("contract.json");
    let raw = std::fs::read_to_string(&path)
        .map_err(|_| "движок transcribe.cpp не установлен → нажми «Скачать» в настройках".to_string())?;
    let c: RuntimeContract =
        serde_json::from_str(&raw).map_err(|e| format!("файл contract.json движка повреждён ({e}) → скачай заново"))?;
    if !c.version.starts_with(RUNTIME_VERSION) {
        return Err(format!(
            "установлен движок версии {}, нужен {RUNTIME_VERSION} → скачай заново",
            c.version
        ));
    }
    if c.header_hash != RUNTIME_HEADER_HASH {
        return Err(format!(
            "ABI движка не совпал ({}, нужен {RUNTIME_HEADER_HASH}) → скачай заново",
            c.header_hash
        ));
    }
    if !c.backends.iter().any(|b| b.eq_ignore_ascii_case("vulkan")) {
        return Err("в установленном движке нет Vulkan → скачай заново".into());
    }
    Ok(c)
}

/// Проверка установленного движка. `full_hash = true` пересчитывает SHA-256 всех файлов из манифеста.
pub fn verify_runtime(runtime_dir: &Path, expected_archive_sha256: Option<&str>, full_hash: bool) -> Result<(), String> {
    verify_contract(runtime_dir)?;
    for rel in CORE_RUNTIME_FILES {
        let p = runtime_dir.join(rel);
        if !p.is_file() {
            return Err(format!("в папке движка нет файла {rel} → скачай заново"));
        }
    }
    let mpath = runtime_manifest_path(runtime_dir);
    let raw = std::fs::read_to_string(&mpath)
        .map_err(|_| "движок не прошёл проверку целостности (нет манифеста) → скачай заново".to_string())?;
    let manifest: RuntimeManifest =
        serde_json::from_str(&raw).map_err(|_| "манифест движка повреждён → скачай заново".to_string())?;
    if manifest.version != RUNTIME_VERSION || manifest.header_hash != RUNTIME_HEADER_HASH {
        return Err("версия движка устарела → скачай заново".into());
    }
    if let Some(exp) = expected_archive_sha256 {
        if !manifest.archive_sha256.eq_ignore_ascii_case(exp) {
            return Err("контрольная сумма движка не совпала → скачай заново".into());
        }
    }
    for (rel, stamp) in &manifest.files {
        let p = runtime_dir.join(rel);
        let meta = std::fs::metadata(&p).map_err(|_| format!("файл движка {rel} пропал → скачай заново"))?;
        if meta.len() != stamp.size {
            return Err(format!("файл движка {rel} изменён → скачай заново"));
        }
        if full_hash {
            let got = sha256_file(&p)?;
            if !got.eq_ignore_ascii_case(&stamp.sha256) {
                return Err(format!("файл движка {rel} повреждён (SHA-256 не совпал) → скачай заново"));
            }
        }
    }
    Ok(())
}

/// Проверка установленных весов GigaAM-Dev Q8_0.
/// Если манифест совпадает по размеру и mtime — быстрая проверка (если `full_hash == false`);
/// иначе и при `full_hash == true` пересчитывается полный SHA-256.
pub fn verify_model(model_file: &Path, expected_sha256: &str, full_hash: bool) -> Result<(), String> {
    let meta = std::fs::metadata(model_file)
        .map_err(|_| "модель GigaAM-Dev не установлена → нажми «Скачать» в настройках".to_string())?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("файл модели GigaAM-Dev пустой → скачай модель заново".into());
    }
    let mpath = model_manifest_path(model_file);
    let mtime = file_mtime_secs(model_file);
    if !full_hash {
        if let Ok(raw) = std::fs::read_to_string(&mpath) {
            if let Ok(m) = serde_json::from_str::<ModelManifest>(&raw) {
                if m.sha256.eq_ignore_ascii_case(expected_sha256) && m.size == meta.len() && m.modified_secs == mtime {
                    return Ok(());
                }
            }
        }
    }
    let got = sha256_file(model_file)?;
    if !got.eq_ignore_ascii_case(expected_sha256) {
        return Err(
            "контрольная сумма модели GigaAM-Dev не совпала (файл повреждён или другая модель) → скачай модель заново"
                .into(),
        );
    }
    // обновим манифест, чтобы дальнейшие быстрые проверки не перечитывали 255 МБ каждый раз
    let manifest = ModelManifest {
        name: MODEL_NAME.into(),
        filename: MODEL_FILENAME.into(),
        sha256: expected_sha256.to_ascii_lowercase(),
        size: meta.len(),
        modified_secs: mtime,
        license: "MIT".into(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&manifest) {
        let _ = std::fs::write(&mpath, json);
    }
    Ok(())
}

/// Быстрая проверка состояния установки на диске.
pub fn install_status(paths: &Paths, sources: &InstallSources) -> (bool, bool) {
    let rt = verify_runtime(&paths.local_runtime_dir(), Some(&sources.runtime_sha256), false).is_ok();
    let model = verify_model(&paths.local_model_file(), &sources.model_sha256, false).is_ok();
    (rt, model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vector() {
        let dir = std::env::temp_dir().join(format!("verba-sha-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("a.bin");
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_verification_catches_tampering() {
        let dir = std::env::temp_dir().join(format!("verba-mver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("model.gguf");
        std::fs::write(&f, b"hello-weights").unwrap();
        let good = sha256_file(&f).unwrap();
        verify_model(&f, &good, true).unwrap();
        assert!(model_manifest_path(&f).is_file());
        verify_model(&f, &good, false).unwrap();

        // Подмена тем же размером — полная проверка ловит обязательно
        std::fs::write(&f, b"HELLOWEIGHTS!").unwrap();
        assert!(verify_model(&f, &good, true).unwrap_err().contains("контрольная сумма"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
