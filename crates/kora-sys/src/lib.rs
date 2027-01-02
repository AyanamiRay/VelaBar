//! Minimal `< 150` LOC OS primitives isolation layer for the **Kora Desktop Ecosystem**.
//!
//! Every business crate and application enforces `#![forbid(unsafe_code)]`.
//! All inherently `unsafe` OS calls (`mmap`, `mlock` + `MADV_DONTDUMP`, `madvise(MADV_DONTNEED)`,
//! `malloc_trim`, PTY `pre_exec(setsid + TIOCSCTTY)`) are audited and safely encapsulated here.

#![deny(unsafe_code)]

use std::fs::File;
use std::io::{self, Read};
use std::ops::Deref;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Read-only memory-mapped file validated to be a non-empty regular file (fonts & `icons.atlas`).
#[derive(Debug)]
pub struct ReadOnlyMmap {
    inner: memmap2::Mmap,
}

impl ReadOnlyMmap {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        Self::from_file(&file)
    }

    pub fn from_file(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot mmap empty or non-regular file",
            ));
        }
        #[expect(unsafe_code, reason = "read-only MAP_PRIVATE mmap of validated non-empty file")]
        let inner = unsafe { memmap2::MmapOptions::new().map(file)? };
        Ok(Self { inner })
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.inner
    }
}

impl Deref for ReadOnlyMmap {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl AsRef<[u8]> for ReadOnlyMmap {
    fn as_ref(&self) -> &[u8] {
        &self.inner
    }
}

/// Disable core dumps (`RLIMIT_CORE = 0`) WITHOUT setting `PR_SET_DUMPABLE = 0`, preserving
/// `/proc/<pid>/exe` and `/proc/<pid>/fd` access for KWin, XDG Portals, IPC `exe` whitelist, and CI.
pub fn disable_core_dumps() {
    #[cfg(unix)]
    {
        use rustix::process::{setrlimit, Resource, Rlimit};
        let _ = setrlimit(
            Resource::Core,
            Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        );
    }
}

/// Lock a sensitive key/password buffer in RAM (`mlock`) and mark it `MADV_DONTDUMP` on Linux.
/// Best-effort if `RLIMIT_MEMLOCK` is tight; returns `true` when `mlock` succeeded.
pub fn lock_secret_memory(buf: &[u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let ptr = buf.as_ptr().cast::<std::ffi::c_void>().cast_mut();
        let len = buf.len();
        #[expect(unsafe_code, reason = "valid live slice pointer for mlock and MADV_DONTDUMP")]
        unsafe {
            let _ = rustix::mm::madvise(ptr, len, rustix::mm::Advice::LinuxDontDump);
            rustix::mm::mlock(ptr, len).is_ok()
        }
    }
    #[cfg(not(target_os = "linux"))]
    false
}

/// Unlock a previously locked secret memory region before drop (caller must `zeroize` first!).
pub fn unlock_secret_memory(buf: &[u8]) {
    #[cfg(target_os = "linux")]
    if !buf.is_empty() {
        let ptr = buf.as_ptr().cast::<std::ffi::c_void>().cast_mut();
        #[expect(unsafe_code, reason = "valid live slice pointer for munlock")]
        unsafe {
            let _ = rustix::mm::munlock(ptr, buf.len());
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = buf;
}

/// Advise the kernel to reclaim physical pages backing an idle contiguous scrollback pool (`MADV_DONTNEED`).
pub fn release_idle_pages(buf: &mut [u8]) {
    #[cfg(target_os = "linux")]
    if buf.len() >= 4096 {
        let start = buf.as_mut_ptr() as usize;
        let aligned = (start + 4095) & !4095;
        let end = (start + buf.len()) & !4095;
        if end > aligned {
            #[expect(unsafe_code, reason = "page-aligned interior range of uniquely borrowed mutable slice")]
            unsafe {
                let _ = rustix::mm::madvise(
                    aligned as *mut std::ffi::c_void,
                    end - aligned,
                    rustix::mm::Advice::DontNeed,
                );
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = buf;
}

/// Release free top-of-heap glibc pages back to the kernel after transient peak allocations.
pub fn trim_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        #[expect(unsafe_code, reason = "thread-safe glibc malloc_trim(0) with no pointers")]
        unsafe {
            unsafe extern "C" {
                fn malloc_trim(pad: usize) -> i32;
            }
            let _ = malloc_trim(0);
        }
    }
}

/// Create a sealed, `O_CLOEXEC` anonymous `memfd` populated with `bytes` (`F_SEAL_SHRINK|GROW|SEAL`),
/// ideal for zero-disk `KoraShot -> KoraAI` image handoff and safe Wayland SHM pools.
#[cfg(target_os = "linux")]
pub fn create_sealed_memfd(name: &std::ffi::CStr, bytes: &[u8]) -> io::Result<File> {
    use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags, SealFlags};
    use std::io::Write;
    let fd = memfd_create(name, MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)
        .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))?;
    let mut file = File::from(fd);
    file.write_all(bytes)?;
    let _ = fcntl_add_seals(
        &file,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    );
    Ok(file)
}

/// Execute a shell command inside an isolated PGID and reap the entire group on `timeout`.
#[must_use]
pub fn run_sandboxed_shell(cmd: &str, timeout: Duration, max_chars: usize) -> Option<String> {
    let mut command = Command::new("sh");
    command
        .args(["-c", cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().ok()? {
            Some(status) => {
                if !status.success() {
                    return None;
                }
                let mut buf = Vec::with_capacity(256);
                let _ = stdout.take(4096).read_to_end(&mut buf);
                let text = String::from_utf8_lossy(&buf);
                let first = text.lines().find(|l| !l.trim().is_empty())?.trim();
                return Some(first.chars().take(max_chars).collect());
            }
            None if Instant::now() >= deadline => {
                #[cfg(unix)]
                if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Configure a child `Command` so it becomes a new session leader (`setsid`) and acquires
/// `slave_fd` as its controlling terminal (`TIOCSCTTY`) — required for job control & `sudo`.
#[cfg(unix)]
pub fn configure_pty_child(cmd: &mut Command, slave_raw_fd: i32) {
    use std::os::unix::process::CommandExt;
    #[expect(unsafe_code, reason = "pre_exec async-signal-safe setsid + TIOCSCTTY in child")]
    unsafe {
        cmd.pre_exec(move || {
            let _ = rustix::process::setsid();
            const TIOCSCTTY: u64 = 0x540E;
            unsafe extern "C" {
                fn ioctl(fd: i32, request: u64, ...) -> i32;
            }
            let _ = ioctl(slave_raw_fd, TIOCSCTTY, 0i32);
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn mmap_and_secret_lock_work_cleanly() {
        disable_core_dumps();
        let mut secret = [0x42u8; 64];
        let _ = lock_secret_memory(&secret);
        unlock_secret_memory(&secret);
        secret.fill(0);

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("atlas.bin");
        let mut f = File::create(&p).unwrap();
        f.write_all(b"KORA_ATLAS").unwrap();
        let mapped = ReadOnlyMmap::open(&p).unwrap();
        assert_eq!(mapped.as_bytes(), b"KORA_ATLAS");
    }
}
