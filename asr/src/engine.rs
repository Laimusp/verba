use super::{
    catalog::{self, Model},
    ffi::{LoadedSession, RunError, TranscribeLib, VulkanDevice},
    *,
};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Instant;

#[derive(Clone, PartialEq, Eq)]
pub struct Key {
    pub model: String,
    pub device: String,
}

#[derive(Default)]
pub struct State {
    pub clients: HashMap<u64, String>,
    pub holds: HashMap<u64, Key>,
    pub active: Option<(u64, Key)>,
    pub loaded: Option<Key>,
    pub devices: Vec<String>,
    pub loads: u64,
    pub queued: usize,
    pub busy: bool,
}

impl State {
    pub fn status(&self, q: &Value) -> Value {
        let device = q["device"]
            .as_str()
            .filter(|v| !v.is_empty())
            .or_else(|| self.devices.first().map(String::as_str));
        let key = self
            .loaded
            .as_ref()
            .filter(|k| q["model"] == k.model && device == Some(&k.device));
        let active = |client: &str| {
            self.active
                .as_ref()
                .filter(|(id, _)| self.clients.get(id).is_some_and(|c| c == client))
                .map(|(_, k)| k)
        };
        let uses = |client: &str| {
            key.is_some_and(|k| {
                active(client) == Some(k)
                    || self
                        .holds
                        .iter()
                        .any(|(id, h)| h == k && self.clients.get(id).is_some_and(|v| v == client))
            })
        };
        let verba = active("verba").or_else(|| {
            self.holds
                .iter()
                .find(|(id, _)| self.clients.get(id).is_some_and(|c| c == "verba"))
                .map(|(_, v)| v)
        });
        json!({"pid":std::process::id(),"loads":self.loads,"loaded":key.is_some(),"shared":uses("verba")&&uses("qed"),
        "verbaConnected":self.clients.values().any(|c|c=="verba"),"qedConnected":self.clients.values().any(|c|c=="qed"),
        "verbaModel":verba.map(|k|&k.model),"verbaDevice":verba.map(|k|&k.device),"device":device,
        "busy":self.busy,"queued":self.queued})
    }
}
struct Engine {
    dir: PathBuf,
    lib: Arc<TranscribeLib>,
    devices: Vec<VulkanDevice>,
    session: Option<(Key, LoadedSession)>,
    state: Shared,
}
fn parse(w: &[u8]) -> Option<Vec<f32>> {
    if w.len() < 44
        || &w[..4] != b"RIFF"
        || &w[8..12] != b"WAVE"
        || u32::from_le_bytes(w[4..8].try_into().ok()?) as usize + 8 != w.len()
    {
        return None;
    }
    let mut i = 12;
    let mut valid = false;
    while i + 8 <= w.len() {
        let n = u32::from_le_bytes(w[i + 4..i + 8].try_into().ok()?) as usize;
        let body = w.get(i + 8..i + 8 + n)?;
        match &w[i..i + 4] {
            b"fmt " => {
                valid = n >= 16
                    && body[..8] == [1, 0, 1, 0, 128, 62, 0, 0]
                    && body[12..16] == [2, 0, 16, 0]
            }
            b"data" if valid && n > 0 && n.is_multiple_of(2) => {
                return Some(
                    body.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| i16::from_le_bytes([p[0], p[1]]) as f32 / 32768.)
                        .collect(),
                )
            }
            _ => {}
        }
        i += 8 + n + (n & 1);
    }
    None
}

impl Engine {
    fn new(root: &Path, state: Shared) -> Result<Self> {
        let dir = root.join("models");
        std::fs::create_dir_all(&dir)?;
        catalog::migrate(&dir);
        let lib =
            TranscribeLib::load(&catalog::runtime(root)?).map_err(|s| Error::new("runtime", s))?;
        let devices = if lib.vulkan_available() {
            lib.vulkan_devices()
        } else {
            vec![]
        };
        state.lock().unwrap().devices = devices.iter().map(|d| d.id.clone()).collect();
        Ok(Self {
            dir,
            lib,
            devices,
            state,
            session: None,
        })
    }
    fn unload(&mut self) {
        self.state.lock().unwrap().loaded = None;
        self.session = None;
    }
    fn held(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.holds.values().any(|k| Some(k) == s.loaded.as_ref())
    }
    fn load(&mut self, key: &Key, abort: &AtomicBool, check: bool) -> Result<u64> {
        let same = self.session.as_ref().is_some_and(|(k, _)| k == key);
        let path = catalog::weights(&self.dir, &key.model);
        if !same || check {
            catalog::verify(&path, &key.model, abort)?
        }
        if same {
            return Ok(0);
        }
        let start = Instant::now();
        self.unload();
        let device = self
            .devices
            .iter()
            .find(|d| d.id == key.device)
            .ok_or_else(no_device)?;
        let mut session = self
            .lib
            .load_session(&path, device)
            .map_err(|e| Error::new("model", e))?;
        session
            .warmup(abort)
            .map_err(|e| Error::new("runtime", e))?;
        self.session = Some((key.clone(), session));
        let mut s = self.state.lock().unwrap();
        s.loaded = Some(key.clone());
        s.loads += 1;
        Ok(start.elapsed().as_millis() as u64)
    }
    fn execute(&mut self, job: &Job) -> Result<Value> {
        let q = &job.q;
        let op = q["op"].as_str().unwrap_or("");
        cancelled(&job.abort)?;
        match op {
            "models" => return Ok(json!({"models":catalog::list(&self.dir)?})),
            "devices" => {
                return Ok(
                    json!({"devices":self.devices.iter().map(|d|json!({"id":d.id,"description":d.description,"name":d.name,"discrete":d.discrete,"memoryTotalMb":d.memory_total>>20})).collect::<Vec<_>>()}),
                )
            }
            "release" => {
                self.state.lock().unwrap().holds.remove(&job.client);
                return Ok(json!({}));
            }
            "import" | "transcribe" | "check" | "hold" => {}
            _ => return Err(invalid()),
        }
        let device = match &q["device"] {
            Value::Null => self.devices.first(),
            Value::String(id) => self.devices.iter().find(|d| &d.id == id),
            _ => return Err(invalid()),
        }
        .ok_or_else(no_device)?
        .id
        .clone();
        let audio = if op == "transcribe" {
            parse(&job.audio).ok_or_else(|| {
                Error::new(
                    "audio",
                    "нужен целый WAV PCM16, моно 16 кГц → повтори запись",
                )
            })?
        } else {
            vec![0.; 8000]
        };
        let mut model = if op == "import" {
            if !q["expectedSha256"].is_null() && !q["expectedSha256"].is_string() {
                return Err(invalid());
            }
            catalog::stage(
                &self.dir,
                Path::new(q["path"].as_str().ok_or_else(invalid)?),
                q["expectedSha256"].as_str(),
                &job.abort,
            )?
        } else {
            catalog::lookup(&self.dir, q["model"].as_str().ok_or_else(invalid)?)?
        };
        let key = Key {
            model: model.id.clone(),
            device,
        };
        self.state.lock().unwrap().active = Some((job.client, key.clone()));
        if op == "hold" && self.held() && self.session.as_ref().is_some_and(|(k, _)| k != &key) {
            self.hold(job, &key)?;
            return Ok(json!({"loaded":false}));
        }
        let previous = self
            .session
            .as_ref()
            .map(|(k, _)| k.clone())
            .filter(|_| self.held());
        let res = self.compute(job, &key, &mut model, op, &audio);
        if res.is_err() {
            if op == "import" && catalog::lookup(&self.dir, &key.model).is_err() {
                if self.session.as_ref().is_some_and(|(k, _)| k == &key) {
                    self.unload()
                }
                let _ = std::fs::remove_file(catalog::weights(&self.dir, &key.model));
            }
            if self.session.is_none() {
                if let Some(old) = previous.filter(|k| k != &key) {
                    let _ = self.load(&old, &AtomicBool::new(false), false);
                }
            }
        }
        res
    }
    fn hold(&self, job: &Job, key: &Key) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        cancelled(&job.abort)?;
        if s.clients.contains_key(&job.client) {
            s.holds.insert(job.client, key.clone());
        }
        Ok(())
    }
    fn compute(
        &mut self,
        job: &Job,
        key: &Key,
        model: &mut Model,
        op: &str,
        audio: &[f32],
    ) -> Result<Value> {
        let load = self.load(key, &job.abort, op == "check")?;
        let (_, session) = self.session.as_mut().unwrap();
        let lang = job.q["language"].as_str().filter(|s| !s.is_empty());
        if lang.is_some_and(|v| !session.languages.iter().any(|s| s == v)) {
            return Err(Error::new("model", "выбери язык из списка модели"));
        }
        let mut response = json!({"device":key.device,"deviceName":session.device_name,"vramMb":session.vram_used_mb,"loadMs":load,"loaded":true});
        if op == "hold" {
            self.hold(job, key)?;
            return Ok(response);
        }
        let start = Instant::now();
        let out = match session.transcribe(audio, &job.abort, lang) {
            Ok(out) => out,
            Err(RunError::Aborted) => return Err(aborted()),
            Err(RunError::BackendFailed(e)) => {
                self.unload();
                return Err(Error::new("runtime", e));
            }
            Err(RunError::Failed(e)) => {
                return Err(Error::new(
                    if e.contains("длинная") {
                        "too_long"
                    } else {
                        "audio"
                    },
                    e,
                ))
            }
        };
        cancelled(&job.abort)?;
        if op == "import" {
            model.languages = session.languages.clone();
            catalog::save(&self.dir, model)?;
            return Ok(json!({"model":model}));
        }
        response["runMs"] = json!(start.elapsed().as_millis() as u64);
        response["melMs"] = json!(out.timings.mel_ms);
        response["encodeMs"] = json!(out.timings.encode_ms);
        response["decodeMs"] = json!(out.timings.decode_ms);
        if op == "transcribe" {
            response["text"] = json!(out.text)
        }
        Ok(response)
    }
}
fn no_device() -> Error {
    Error::new(
        "device",
        "нет выбранной видеокарты Vulkan → проверь драйвер или выбери другую карту",
    )
}

pub fn worker(root: PathBuf, state: Shared, rx: Receiver<Job>) {
    let mut engine = Engine::new(&root, state.clone());
    loop {
        let job = match rx.recv_timeout(Duration::from_secs(3)) {
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if let Ok(e) = &mut engine {
                    if !e.held() {
                        e.unload()
                    }
                }
                continue;
            }
            Ok(job) => job,
        };
        {
            let mut s = state.lock().unwrap();
            s.queued -= 1;
            s.busy = true;
        }
        let result = match &mut engine {
            Err(e) => Err(e.clone()),
            Ok(e) => e.execute(&job),
        };
        {
            let mut s = state.lock().unwrap();
            s.busy = false;
            s.active = None;
        }
        if job.q["op"] == "release" {
            if let Ok(e) = &mut engine {
                if !e.held() {
                    e.unload()
                }
            }
        }
        let mut pending = job.pending.lock().unwrap();
        pending.remove(job.q["id"].as_str().unwrap());
        respond(
            &job.reply,
            &job.q,
            if job.abort.load(Ordering::Acquire) {
                Err(aborted())
            } else {
                result
            },
        );
    }
}
