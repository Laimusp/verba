//! One listener per profile. No network, UI, microphone, clipboard or history.
mod catalog;
mod engine;
mod ffi;
use qed_asr::*;
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::HashMap,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::NamedPipeServer,
    sync::mpsc,
    time::timeout,
};

#[derive(Clone)]
struct Error(&'static str, Cow<'static, str>);
impl Error {
    fn new(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self(code, message.into())
    }
}
impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::new(
            "io",
            "не удалось прочитать или сохранить файл → проверь доступ и место на диске",
        )
    }
}
type Result<T> = std::result::Result<T, Error>;
fn invalid() -> Error {
    Error::new("invalid", "неверный запрос → обнови приложение")
}
fn aborted() -> Error {
    Error::new("cancelled", "операция отменена")
}
fn busy() -> Error {
    Error::new("busy", "очередь заполнена → повтори через несколько секунд")
}
fn cancelled(flag: &AtomicBool) -> Result<()> {
    if flag.load(Ordering::Acquire) {
        Err(aborted())
    } else {
        Ok(())
    }
}
type Shared = Arc<Mutex<engine::State>>;
type Pending = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;
type Replies = mpsc::Sender<Value>;
struct Job {
    client: u64,
    q: Value,
    audio: Vec<u8>,
    abort: Arc<AtomicBool>,
    pending: Pending,
    reply: Replies,
}

fn respond(tx: &Replies, q: &Value, result: Result<Value>) {
    let mut v = match result {
        Ok(mut data) => {
            data["ok"] = json!(true);
            data
        }
        Err(Error(code, msg)) => json!({"ok":false,"code":code,"message":msg}),
    };
    v["id"] = q["id"].clone();
    if serde_json::to_vec(&v).unwrap().len() > 65536 {
        v = json!({"ok":false,"code":"invalid","message":"ответ слишком длинный → сократи запись или каталог","id":q["id"]})
    }
    let _ = tx.try_send(v);
}

async fn session(
    mut pipe: NamedPipeServer,
    client: u64,
    state: Shared,
    jobs: SyncSender<Job>,
) -> io::Result<()> {
    let hello = timeout(Duration::from_secs(15), read_json(&mut pipe)).await??;
    if hello["op"] != "hello"
        || hello["protocol"] != 1
        || !matches!(hello["client"].as_str(), Some("verba" | "qed"))
    {
        return write_json(&mut pipe,&json!({"id":hello["id"],"ok":false,"code":"protocol","message":"обнови обе программы до совместимой версии"})).await;
    }
    write_json(&mut pipe,&json!({"id":hello["id"],"ok":true,"version":VERSION,"protocol":1,"capabilities":OPS,"pid":std::process::id()})).await?;
    state
        .lock()
        .unwrap()
        .clients
        .insert(client, hello["client"].as_str().unwrap().into());
    let (mut r, mut w) = tokio::io::split(pipe);
    let (tx, mut rx) = mpsc::channel::<Value>(24);
    let pending = Pending::default();
    let writer = async {
        while let Some(answer) = rx.recv().await {
            timeout(Duration::from_secs(20), write_json(&mut w, &answer)).await??;
        }
        Ok::<_, io::Error>(())
    };
    let reader = async {
        loop {
            let q = read_json(&mut r).await?;
            let id = q["id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 80)
                .ok_or(io::ErrorKind::InvalidData)?
                .to_owned();
            let op = q["op"].as_str().unwrap_or("");
            let n = q["audioBytes"].as_u64().unwrap_or(0);
            if n > MAX_AUDIO as u64 || (op == "transcribe") != (n != 0) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut audio = vec![0; n as usize];
            if n > 0 {
                timeout(Duration::from_secs(15), r.read_exact(&mut audio)).await??;
            }
            if tx.capacity() < 6 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let mut map = pending.lock().unwrap();
            let result = if map.contains_key(&id) {
                Err(invalid())
            } else if op == "cancel" {
                if let Some(flag) = q["target"].as_str().and_then(|k| map.get(k)) {
                    flag.store(true, Ordering::Release)
                }
                Ok(json!({}))
            } else if op == "status" {
                Ok(state.lock().unwrap().status(&q))
            } else if map.len() >= 4 {
                Err(busy())
            } else {
                let abort = Arc::new(AtomicBool::new(false));
                let job = Job {
                    client,
                    q: q.clone(),
                    audio,
                    abort: abort.clone(),
                    pending: pending.clone(),
                    reply: tx.clone(),
                };
                let mut s = state.lock().unwrap();
                if jobs.try_send(job).is_ok() {
                    s.queued += 1;
                    map.insert(id, abort);
                    continue;
                }
                Err(busy())
            };
            respond(&tx, &q, result);
        }
    };
    let result = tokio::select! {res=reader=>res,res=writer=>res};
    for flag in pending.lock().unwrap().values() {
        flag.store(true, Ordering::Release)
    }
    let mut s = state.lock().unwrap();
    s.clients.remove(&client);
    s.holds.remove(&client);
    result
}

async fn serve(root: PathBuf) -> io::Result<()> {
    if elevated()? || !root.is_absolute() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let _owner = lock(&root, "server.lock")?;
    let mut next = listener(&root, true)?;
    let state = Shared::default();
    let (tx, rx) = std::sync::mpsc::sync_channel(12);
    let dir = root.clone();
    let worker_state = state.clone();
    let worker = std::thread::spawn(move || engine::worker(dir, worker_state, rx));
    let mut clients = tokio::task::JoinSet::new();
    let mut id = 0;
    let mut idle = std::time::Instant::now();
    loop {
        tokio::select! {
            res=next.connect(),if clients.len()<16=>{
                res?;
                let pipe=std::mem::replace(&mut next,listener(&root,false)?);
                id+=1;
                clients.spawn(session(pipe,id,state.clone(),tx.clone()));
            }
            _=clients.join_next(),if !clients.is_empty()=>{idle=std::time::Instant::now();}
            _=tokio::time::sleep(Duration::from_secs(1))=>{
                if worker.is_finished(){return Err(io::ErrorKind::BrokenPipe.into())}
                if clients.is_empty() && idle.elapsed()>Duration::from_secs(6){break}
            }
        }
    }
    drop(next);
    drop(tx);
    let _ = worker.join();
    Ok(())
}

async fn bridge() -> io::Result<()> {
    let pipe = connect(&std::env::current_exe()?, &home()?).await?;
    let (mut r, mut w) = tokio::io::split(pipe);
    // A blocked stdin must not keep the adapter alive after a broken pipe.
    let (tx, mut rx) = mpsc::channel(4);
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut b = [0; 16384];
        while let Ok(n) = input.read(&mut b) {
            if n == 0 || tx.blocking_send(b[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut out = io::stdout().lock();
    let mut b = [0; 16384];
    loop {
        tokio::select! {
            part=rx.recv()=>match part{None=>return Ok(()),Some(bytes)=>w.write_all(&bytes).await?},
            res=r.read(&mut b)=>{let n=res?;if n==0{return Ok(())}out.write_all(&b[..n])?;out.flush()?;}
        }
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("bridge") => bridge().await,
        Some("serve") => {
            serve(PathBuf::from(
                args.next().ok_or(io::ErrorKind::InvalidInput)?,
            ))
            .await
        }
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}
