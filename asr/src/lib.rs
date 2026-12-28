//! Windows transport shared by the Rust client and the stdio adapter.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
};
mod win;
pub use win::{elevated, listener};
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GIGA: &str = "058bf20a7e3ad2184b25178aa4ec00fcaf6f7622d4563641521d0e98f6b7448b";
pub const MAX_AUDIO: usize = 32 * 1024 * 1024;
pub const OPS: [&str; 9] = [
    "status",
    "devices",
    "models",
    "import",
    "check",
    "hold",
    "release",
    "transcribe",
    "cancel",
];

pub fn home() -> io::Result<PathBuf> {
    let p = if let Some(dir) = std::env::var_os("QED_ASR_HOME") {
        PathBuf::from(dir)
    } else {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or(io::ErrorKind::NotFound)?)
            .join("QED-ASR")
    };
    if !p.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(p)
}
fn channel(dir: &Path) -> io::Result<String> {
    let scope = dir.canonicalize()?.to_string_lossy().to_lowercase();
    Ok(format!(
        r"\\.\pipe\QED-ASR-{}-{:x}",
        win::sid()?,
        Sha256::digest(scope.as_bytes())
    ))
}

pub fn lock(dir: &Path, name: &str) -> io::Result<fs::File> {
    fs::create_dir_all(dir)?;
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?;
    f.try_lock()?;
    Ok(f)
}

pub async fn connect(exe: &Path, dir: &Path) -> io::Result<NamedPipeClient> {
    connect_with(exe, dir, win::start).await
}

/// The tray can delegate startup to the interactive shell under the same
/// startup lock. It must still authenticate the server before sending audio.
pub async fn connect_with(
    exe: &Path,
    dir: &Path,
    start: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<NamedPipeClient> {
    fs::create_dir_all(dir)?;
    let pipe = channel(dir)?;
    let mut guard = None;
    let mut launched = false;
    for _ in 0..250 {
        match ClientOptions::new().open(&pipe) {
            Ok(c) => {
                win::authenticate(&c, exe)?;
                return Ok(c);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if guard.is_some() && !launched {
                    start(exe, dir)?;
                    launched = true;
                } else if guard.is_none() {
                    guard = lock(dir, "startup.lock").ok();
                    if guard.is_some() {
                        continue;
                    } // recheck after acquiring the lock
                }
            }
            Err(e) if e.raw_os_error() == Some(231) => {}
            Err(e) => return Err(e),
        }
        tokio::time::sleep(Duration::from_millis(32)).await;
    }
    Err(io::ErrorKind::TimedOut.into())
}

pub async fn read_json(r: &mut (impl AsyncRead + Unpin)) -> io::Result<Value> {
    let size = r.read_u32_le().await?;
    if !(1..=65536).contains(&size) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; size as usize];
    r.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}
pub async fn write_json(w: &mut (impl AsyncWrite + Unpin), value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > 65536 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    w.write_u32_le(bytes.len() as u32).await?;
    w.write_all(&bytes).await
}
