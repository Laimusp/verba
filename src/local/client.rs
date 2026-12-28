//! Synchronous facade for the dedicated local worker and CLI only.
use super::{InstallError, InstallProgress, InstallProxy, InstallSources};
use crate::config::Paths;
use qed_asr::{read_json, write_json, GIGA, OPS, VERSION};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::windows::named_pipe::NamedPipeClient,
    time::{sleep, timeout},
};

#[cfg(bundled_asr)]
static BUNDLE: &[u8] = include_bytes!("../../target/asr/qed-asr.exe");
#[cfg(not(bundled_asr))]
static BUNDLE: &[u8] = &[];

const BROKEN: &str = "нет связи с локальным движком → обнови обе программы или повтори запись локально";
const CORRUPT: &str = "локальный движок повреждён → переустанови Вербу";

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub languages: Vec<String>,
}

fn root(paths: &Paths) -> io::Result<PathBuf> {
    if std::env::var_os("QED_ASR_HOME").is_none() && paths.config_dir == paths.data_dir {
        std::path::absolute(paths.data_dir.join("QED-ASR"))
    } else {
        qed_asr::home()
    }
}

/// Concurrent installers publish only complete files and verify the winner.
fn install(dir: &Path) -> Result<PathBuf, String> {
    let manifest: Value = serde_json::from_str(include_str!("../../asr/manifest.json")).unwrap();
    let hash = manifest["sha256"].as_str().unwrap();
    if manifest["version"] != VERSION || manifest["protocol"] != 1 {
        return Err(CORRUPT.into());
    }
    let bin = dir.join("bin").join(VERSION).join(hash);
    let exe = bin.join("qed-asr.exe");
    if !exe.exists() {
        if format!("{:x}", Sha256::digest(BUNDLE)) != hash {
            return Err("движок не установлен → используй полную сборку Вербы".into());
        }
        fs::create_dir_all(&bin).map_err(|_| CORRUPT)?;
        let tmp = bin.join(format!("verba-{}-{:?}.tmp", std::process::id(), std::thread::current().id()));
        fs::write(&tmp, BUNDLE).map_err(|_| "не удалось установить движок → проверь место на диске")?;
        if fs::rename(&tmp, &exe).is_err() {
            let _ = fs::remove_file(tmp);
        }
    }
    if super::spec::sha256_file(&exe).map_err(|_| CORRUPT)? != hash {
        return Err(CORRUPT.into());
    }
    Ok(exe)
}

pub struct Client {
    dir: PathBuf,
    runtime: tokio::runtime::Runtime,
    pipe: Option<NamedPipeClient>,
    id: u64,
    pub model: String,
    pub language: Option<String>,
}
impl Client {
    pub fn new(paths: &Paths) -> io::Result<Self> {
        Ok(Self {
            dir: root(paths)?,
            runtime: tokio::runtime::Builder::new_current_thread().enable_all().build()?,
            pipe: None,
            id: 0,
            model: GIGA.into(),
            language: None,
        })
    }
    pub fn release(&mut self) {
        if self.pipe.is_some() && self.call(json!({"op":"release"})).is_err() {
            self.disconnect();
        }
    }
    pub fn disconnect(&mut self) {
        self.pipe = None
    }
    pub fn call(&mut self, q: Value) -> Result<Value, String> {
        self.request(q, &[], &AtomicBool::new(false))
    }
    pub fn request(&mut self, mut q: Value, audio: &[u8], abort: &AtomicBool) -> Result<Value, String> {
        if audio.len() > qed_asr::MAX_AUDIO {
            return Err("запись слишком длинная для локального режима".into());
        }
        if abort.load(Ordering::Acquire) {
            return Err("отменено".into());
        }
        if self.pipe.is_none() {
            let exe = install(&self.dir)?;
            let dir = &self.dir;
            self.pipe = Some(
                self.runtime
                    .block_on(async {
                        timeout(Duration::from_secs(20), async {
                            let connection = if crate::autostart::is_elevated() {
                                qed_asr::connect_with(&exe, dir, crate::autostart::start_recognizer).await
                            } else {
                                qed_asr::connect(&exe, dir).await
                            };
                            let mut pipe = connection.inspect_err(|e| {
                                crate::warn!("локальный канал: {:?}, код {:?}", e.kind(), e.raw_os_error())
                            })?;
                            write_json(&mut pipe, &json!({"id":"hello","op":"hello","client":"verba","protocol":1}))
                                .await?;
                            let reply = read_json(&mut pipe).await?;
                            if reply["ok"] != true
                                || reply["protocol"] != 1
                                || reply["version"] != VERSION
                                || !reply["capabilities"]
                                    .as_array()
                                    .is_some_and(|caps| OPS.iter().all(|op| caps.iter().any(|c| c == op)))
                            {
                                return Err(io::ErrorKind::InvalidData.into());
                            }
                            Ok::<_, io::Error>(pipe)
                        })
                        .await
                    })
                    .map_err(|_| BROKEN)?
                    .map_err(|_| BROKEN)?,
            );
        }
        let mut pipe = self.pipe.take().unwrap();
        self.id += 1;
        let id = self.id.to_string();
        q["id"] = json!(id);
        if q["model"].is_null() && q["op"] != "import" {
            q["model"] = json!(self.model);
            q["language"] = json!(self.language)
        }
        if !audio.is_empty() {
            q["audioBytes"] = json!(audio.len())
        }
        let result = self
            .runtime
            .block_on(async {
                timeout(Duration::from_secs(300), async {
                    write_json(&mut pipe, &q).await?;
                    pipe.write_all(audio).await?;
                    let mut answer = std::pin::pin!(read_json(&mut pipe));
                    loop {
                        tokio::select! {
                            res=&mut answer=>return res,
                            _=sleep(Duration::from_millis(25))=>if abort.load(Ordering::Acquire){
                                // Drop the connection. The server cancels only this client's jobs.
                                return Err(io::ErrorKind::Interrupted.into())
                            }
                        }
                    }
                })
                .await
            })
            .map_err(|_| "движок не ответил вовремя → повтори запись локально")?
            .map_err(|_| BROKEN)?;
        if result["id"] != id {
            return Err(BROKEN.into());
        }
        self.pipe = Some(pipe);
        if result["ok"] != true {
            return Err(result["message"].as_str().unwrap_or(BROKEN).into());
        }
        Ok(result)
    }
    pub fn models(&mut self, paths: &Paths) -> Result<Vec<Model>, String> {
        let mut models: Vec<Model> =
            serde_json::from_value(self.call(json!({"op":"models"}))?["models"].take()).map_err(|_| BROKEN)?;
        // A portable Verba profile can still contain the original verified GigaAM.
        if !models.iter().any(|m| m.id == GIGA) && paths.local_model_file().is_file() {
            let path = std::path::absolute(paths.local_model_file()).map_err(|_| CORRUPT)?;
            if let Ok(v) = self.call(json!({"op":"import","path":path,"expectedSha256":GIGA})) {
                models.push(serde_json::from_value(v["model"].clone()).map_err(|_| BROKEN)?);
            }
        }
        Ok(models)
    }
}

pub fn install_giga(
    paths: &Paths,
    sources: InstallSources,
    proxy: Option<&InstallProxy>,
    cancel: Arc<AtomicBool>,
    progress: impl FnMut(InstallProgress),
) -> Result<bool, InstallError> {
    let mut c = Client::new(paths).map_err(|e| InstallError::Io(e.to_string()))?;
    let has = c.call(json!({"op":"models"})).map_err(InstallError::Io)?["models"]
        .as_array()
        .is_some_and(|v| v.iter().any(|m| m["id"] == GIGA));
    if has {
        return c.request(json!({"op":"check"}), &[], &cancel).map(|_| false).map_err(InstallError::Io);
    }
    // Keep an old installation intact. New downloads are temporary until the
    // service has checked and registered the copy in the shared catalogue.
    let original = paths.local_model_file();
    let existing = original.is_file() && super::spec::sha256_file(&original).is_ok_and(|hash| hash == GIGA);
    let path = if existing {
        original
    } else {
        c.runtime.block_on(super::install::download_giga(paths, &sources, proxy, &cancel, progress))?
    };
    let absolute = std::path::absolute(&path).map_err(|e| InstallError::Io(e.to_string()))?;
    let result = c.request(json!({"op":"import","path":absolute,"expectedSha256":GIGA}), &[], &cancel);
    if !existing {
        let _ = fs::remove_file(path);
    }
    if cancel.load(Ordering::Acquire) {
        return Err(InstallError::Cancelled);
    }
    result.map(|_| false).map_err(InstallError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a desktop Windows session and the pinned component"]
    fn launch_through_explorer() {
        let root = qed_asr::home().unwrap();
        assert!(root.file_name().unwrap().to_string_lossy().starts_with("asr-test-"));
        let exe = install(&root).unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut pipe = qed_asr::connect_with(&exe, &root, crate::autostart::start_recognizer).await.unwrap();
            write_json(&mut pipe, &json!({"id":"1","op":"hello","protocol":1,"client":"verba"})).await.unwrap();
            assert_eq!(read_json(&mut pipe).await.unwrap()["version"], VERSION);
        })
    }
}
