//! Keep the GPU process at the user's normal integrity level, including when
//! the tray has been launched by Task Scheduler with highest privileges.
use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    System::{Pipes::GetNamedPipeServerProcessId, Threading::*},
};

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}
fn token() -> io::Result<OwnedHandle> {
    let mut h = null_mut();
    unsafe {
        checked(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h))?;
        Ok(OwnedHandle::from_raw_handle(h))
    }
}
fn info(kind: TOKEN_INFORMATION_CLASS) -> io::Result<usize> {
    let h = token()?;
    let mut data = 0usize;
    let mut size = 0;
    unsafe {
        checked(GetTokenInformation(
            h.as_raw_handle(),
            kind,
            std::ptr::addr_of_mut!(data).cast(),
            if kind == TokenElevation {
                4
            } else {
                size_of::<usize>() as u32
            },
            &mut size,
        ))?;
    }
    Ok(data)
}
pub fn elevated() -> io::Result<bool> {
    Ok(info(TokenElevation)? != 0)
}
pub(super) fn sid() -> io::Result<String> {
    // TOKEN_USER contains a pointer into this buffer. Keep it at the same address.
    let h = token()?;
    let mut data = [0usize; 64];
    let mut size = 0;
    let mut ptr = null_mut();
    unsafe {
        checked(GetTokenInformation(
            h.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            std::mem::size_of_val(&data) as u32,
            &mut size,
        ))?;
        checked(ConvertSidToStringSidW(data[0] as _, &mut ptr))?;
        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1
        }
        let result = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        LocalFree(ptr.cast());
        Ok(result)
    }
}

pub fn listener(dir: &Path, first: bool) -> io::Result<NamedPipeServer> {
    let name = super::channel(dir)?;
    let acl = wide(format!("D:P(A;;GA;;;{})", sid()?));
    let mut sd = null_mut();
    unsafe {
        checked(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        ))?;
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as _,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let res = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                (&mut sa as *mut SECURITY_ATTRIBUTES).cast(),
            );
        LocalFree(sd);
        res
    }
}

pub(super) fn authenticate(c: &NamedPipeClient, expected: &Path) -> io::Result<()> {
    let mut pid = 0;
    let mut buf = vec![0u16; 32768];
    let mut size = buf.len() as u32;
    unsafe {
        checked(GetNamedPipeServerProcessId(c.as_raw_handle(), &mut pid))?;
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let h = OwnedHandle::from_raw_handle(h);
        checked(QueryFullProcessImageNameW(
            h.as_raw_handle(),
            0,
            buf.as_mut_ptr(),
            &mut size,
        ))?;
    }
    let path = String::from_utf16_lossy(&buf[..size as usize]);
    if Path::new(&path).canonicalize()? != expected.canonicalize()? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn start(exe: &Path, root: &Path) -> io::Result<()> {
    let app = wide(exe);
    let cwd = wide(root);
    let command = || {
        wide(format!(
            "\"{}\" serve \"{}\"",
            exe.display(),
            root.display()
        ))
    };
    unsafe {
        let mut startup: STARTUPINFOW = std::mem::zeroed();
        startup.cb = size_of::<STARTUPINFOW>() as _;
        let mut pi = std::mem::zeroed();
        if elevated()? {
            // Never execute the user-writable package as the elevated tray user.
            let h = OwnedHandle::from_raw_handle(info(TokenLinkedToken)? as _);
            checked(CreateProcessWithTokenW(
                h.as_raw_handle(),
                0,
                app.as_ptr(),
                command().as_mut_ptr(),
                CREATE_NO_WINDOW,
                null(),
                cwd.as_ptr(),
                &startup,
                &mut pi,
            ))?;
        } else {
            // Stdio::null alone leaves other inheritable handles open, including
            // Node's redirected output stream. Close ALL inheritance at launch.
            let mut launch = |flags| {
                checked(CreateProcessW(
                    app.as_ptr(),
                    command().as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    CREATE_NO_WINDOW | flags,
                    null(),
                    cwd.as_ptr(),
                    &startup,
                    &mut pi,
                ))
            };
            if let Err(e) = launch(CREATE_BREAKAWAY_FROM_JOB) {
                if e.kind() != io::ErrorKind::PermissionDenied {
                    return Err(e);
                }
                launch(0)?;
            }
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(())
}
