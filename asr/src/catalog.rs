//! Only the server writes the catalogue. A model becomes selectable on atomic
//! publication of its metadata, after a successful Vulkan run.
use super::{cancelled, Error, Result};
use qed_asr::GIGA;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

const LIMIT: u64 = 8 << 30;
const RUNTIME: &[u8] = include_bytes!("../../target/transcribe.tar.gz");
const DIGEST: &str = "d30604227513b5b6545544940806379b5d4e2349efd47265d4db6611cdab453f";
const BAD: Error = Error(
    "model",
    std::borrow::Cow::Borrowed("нужен целый речевой файл GGUF до 8 ГБ"),
);
pub const MISSING: Error = Error(
    "model",
    std::borrow::Cow::Borrowed("модель не установлена → добавь файл или нажми «Скачать»"),
);

pub fn runtime(root: &Path) -> Result<PathBuf> {
    if format!("{:x}", Sha256::digest(RUNTIME)) != DIGEST {
        return Err(Error::new(
            "runtime",
            "повреждён комплект → переустанови движок",
        ));
    }
    let dir = root.join("runtime").join(DIGEST);
    let mut files = std::collections::BTreeSet::new();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(RUNTIME));
    for entry in archive.entries()? {
        let mut f = entry?;
        if !f.header().entry_type().is_file() {
            continue;
        }
        let relative = f
            .path()?
            .strip_prefix("transcribe-native-windows-x86_64-cpu-vulkan")
            .map_err(|_| BAD)?
            .to_owned();
        let target = dir.join(&relative);
        files.insert(target.clone());
        let mut expected = Vec::new();
        f.read_to_end(&mut expected)?;
        if fs::metadata(&target).is_ok_and(|m| m.len() == expected.len() as u64)
            && fs::read(&target)? == expected
        {
            continue;
        }
        fs::create_dir_all(target.parent().unwrap())?;
        let temp = target.with_extension("installing");
        fs::write(&temp, &expected)?;
        fs::rename(temp, target)?;
    }
    for entry in fs::read_dir(&dir)? {
        let file = entry?.path();
        if file.is_file() && !files.contains(&file) {
            return Err(Error::new(
                "runtime",
                "посторонний файл рядом с движком → проверь установку",
            ));
        }
    }
    let contract: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("contract.json"))?).map_err(|_| BAD)?;
    if contract["header_hash"] != "bbf5386cbd965136" || contract["version"] != "0.6.0" {
        return Err(Error::new(
            "runtime",
            "несовместимая версия библиотеки → обнови движок",
        ));
    }
    Ok(dir)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub bytes: u64,
    pub languages: Vec<String>,
}

pub fn valid(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
pub fn weights(dir: &Path, id: &str) -> PathBuf {
    debug_assert!(valid(id));
    dir.join(format!("{id}.gguf"))
}

pub fn lookup(dir: &Path, id: &str) -> Result<Model> {
    if !valid(id) {
        return Err(MISSING);
    }
    let info = dir.join(format!("{id}.json"));
    if !fs::metadata(&info).is_ok_and(|m| m.len() < 32768) {
        return Err(MISSING);
    }
    let m: Model = serde_json::from_slice(&fs::read(info)?).map_err(|_| MISSING)?;
    if m.id != id
        || !(24..=LIMIT).contains(&m.bytes)
        || !fs::metadata(weights(dir, id)).is_ok_and(|f| f.len() == m.bytes)
    {
        return Err(MISSING);
    }
    Ok(m)
}

pub fn list(dir: &Path) -> Result<Vec<Model>> {
    let mut models = Vec::new();
    for file in fs::read_dir(dir)? {
        let p = file?.path();
        if p.extension().is_some_and(|e| e == "json") {
            if let Some(id) = p.file_stem().and_then(|v| v.to_str()) {
                if let Ok(model) = lookup(dir, id) {
                    models.push(model)
                }
            }
        }
    }
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(models)
}

pub fn save(dir: &Path, m: &Model) -> Result<()> {
    let tmp = dir.join("register.tmp");
    fs::write(&tmp, serde_json::to_vec(m).map_err(|_| BAD)?)?;
    fs::rename(tmp, dir.join(format!("{}.json", m.id)))?;
    Ok(())
}

fn stream(path: &Path, mut out: impl Write, abort: &AtomicBool) -> Result<(String, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut input = File::options().read(true).share_mode(1).open(path)?;
    let meta = input.metadata()?;
    if !meta.is_file() || !(24..=LIMIT).contains(&meta.len()) {
        return Err(BAD);
    }
    let mut buffer = vec![0; 256 * 1024];
    let mut hasher = Sha256::new();
    let mut count = 0;
    loop {
        cancelled(abort)?;
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        if count == 0
            && (n < 24
                || &buffer[..4] != b"GGUF"
                || !matches!(u32::from_le_bytes(buffer[4..8].try_into().unwrap()), 2 | 3)
                || [8, 16].iter().any(|&i| {
                    !(1..=1_000_000)
                        .contains(&u64::from_le_bytes(buffer[i..i + 8].try_into().unwrap()))
                }))
        {
            return Err(BAD);
        }
        count += n as u64;
        if count > meta.len() {
            return Err(BAD);
        }
        hasher.update(&buffer[..n]);
        out.write_all(&buffer[..n])?;
    }
    if count != meta.len() {
        return Err(BAD);
    }
    Ok((format!("{:x}", hasher.finalize()), count))
}

pub fn verify(path: &Path, id: &str, abort: &AtomicBool) -> Result<()> {
    if stream(path, io::sink(), abort)?.0 != id {
        return Err(BAD);
    }
    Ok(())
}

pub fn stage(dir: &Path, src: &Path, expected: Option<&str>, abort: &AtomicBool) -> Result<Model> {
    use std::path::{Component, Prefix};
    if !matches!(src.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
        || !src.is_absolute()
        || !src
            .extension()
            .is_some_and(|v| v.eq_ignore_ascii_case("gguf"))
    {
        return Err(BAD);
    }
    let tmp = dir.join("import.tmp");
    let result = (|| {
        let mut out = File::create(&tmp)?;
        let (id, bytes) = stream(src, &mut out, abort)?;
        if expected.is_some_and(|v| !id.eq_ignore_ascii_case(v)) {
            return Err(Error::new(
                "model",
                "контрольная сумма не совпала → скачай файл заново",
            ));
        }
        out.sync_all()?;
        drop(out);
        let target = weights(dir, &id);
        cancelled(abort)?;
        if !target.exists() || verify(&target, &id, abort).is_err() {
            cancelled(abort)?;
            fs::rename(&tmp, target)?;
        }
        let name = if id == GIGA {
            "GigaAM-Dev Q8_0".into()
        } else {
            src.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .chars()
                .filter(|c| !c.is_control())
                .take(90)
                .collect()
        };
        Ok(lookup(dir, &id).unwrap_or(Model {
            id,
            bytes,
            name,
            languages: vec![],
        }))
    })();
    let _ = fs::remove_file(tmp);
    result
}

pub fn migrate(dir: &Path) {
    if std::env::var_os("QED_ASR_HOME").is_some() || lookup(dir, GIGA).is_ok() {
        return;
    }
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        let path = PathBuf::from(base).join(r"Verba\local\models\GigaAM-Dev-Q8_0.gguf");
        if path.is_file() {
            if let Ok(m) = stage(dir, &path, Some(GIGA), &AtomicBool::new(false)) {
                let _ = save(dir, &m);
            }
        }
    }
}
