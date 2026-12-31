//! Downloads, through Windows' own HTTPS (WinHTTP: its certificates and proxy settings) and its SHA-256.
//! Only Settings › Installs uses this, and only after a click. Nothing about this PC or its user is sent along.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows_sys::Win32::Foundation::GetLastError;
#[cfg(windows)]
use windows_sys::Win32::Networking::WinHttp::*;
#[cfg(windows)]
use windows_sys::Win32::Security::Cryptography::*;

#[cfg(windows)]
use crate::win::wide;

#[cfg(windows)]
/// SHA-256 as the bytes come in.
pub struct Sha256(BCRYPT_HASH_HANDLE);

#[cfg(windows)]
impl Sha256 {
    pub fn new() -> Self {
        let mut h: BCRYPT_HASH_HANDLE = std::ptr::null_mut();
        let rc = unsafe { BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut h, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0) };
        assert!(rc == 0, "SHA-256 isn't available ({rc:#x})");
        Sha256(h)
    }

    pub fn add(&mut self, data: &[u8]) {
        for part in data.chunks(1 << 30) {
            let rc = unsafe { BCryptHashData(self.0, part.as_ptr(), part.len() as u32, 0) };
            assert!(rc == 0, "SHA-256 failed ({rc:#x})");
        }
    }

    pub fn hex(self) -> String {
        let mut out = [0u8; 32];
        let rc = unsafe { BCryptFinishHash(self.0, out.as_mut_ptr(), 32, 0) };
        assert!(rc == 0, "SHA-256 failed ({rc:#x})");
        out.iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(windows)]
impl Drop for Sha256 {
    fn drop(&mut self) {
        unsafe { BCryptDestroyHash(self.0) };
    }
}

#[cfg(windows)]
struct Handle(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

#[cfg(unix)]
pub use crate::linux::net::{Answer, Sha256};

/// GET `url`, from byte `from` on.
#[cfg(unix)]
pub fn get(url: &str, from: u64) -> Result<Answer, String> {
    crate::linux::net::get(url, from, |u| split(u).is_some())
}

/// (secure, host, port, path) of an address. Plain http only for this PC itself (the tests' server).
fn split(url: &str) -> Option<(bool, String, u16, String)> {
    let (secure, rest) = match url.strip_prefix("https://") {
        Some(r) => (true, r),
        None => (false, url.strip_prefix("http://127.0.0.1:").map(|_| &url["http://".len()..])?),
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = match host.split_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (host, 443),
    };
    (!host.is_empty() && !host.contains('@')).then(|| (secure, host.to_string(), port, format!("/{path}")))
}

#[cfg(windows)]
/// An answer being read. The handles close in this order: request, connection, session.
pub struct Answer {
    pub status: u16,
    /// a part of the file: where it starts
    pub from: Option<u64>,
    request: Handle,
    _connection: Handle,
    _session: Handle,
}

#[cfg(windows)]
fn net_error() -> String {
    match unsafe { GetLastError() } {
        12002 => "the server took too long to answer".into(),
        12007 => "the server's address wasn't found: is this PC online?".into(),
        12029 => "couldn't connect: is this PC online?".into(),
        12030 | 12152 => "the connection was lost".into(),
        12175 => "a secure connection couldn't be made".into(),
        c => format!("network error {c}"),
    }
}

#[cfg(windows)]
/// GET `url`, from byte `from` on.
pub fn get(url: &str, from: u64) -> Result<Answer, String> {
    let (secure, host, port, path) = split(url).ok_or("that isn't an https address")?;
    unsafe {
        let session = Handle(WinHttpOpen(wide("QwkTray").as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, std::ptr::null(), std::ptr::null(), 0));
        if session.0.is_null() {
            return Err(net_error());
        }
        WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 60_000);
        let connection = Handle(WinHttpConnect(session.0, wide(&host).as_ptr(), port, 0));
        if connection.0.is_null() {
            return Err(net_error());
        }
        let request = Handle(WinHttpOpenRequest(connection.0, wide("GET").as_ptr(), wide(&path).as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
                                                if secure { WINHTTP_FLAG_SECURE } else { 0 }));
        if request.0.is_null() {
            return Err(net_error());
        }
        let range = wide(&format!("Range: bytes={from}-"));
        let (head, len) = if from > 0 { (range.as_ptr(), u32::MAX) } else { (std::ptr::null(), 0) };
        if WinHttpSendRequest(request.0, head, len, std::ptr::null(), 0, 0, 0) == 0 || WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0 {
            return Err(net_error());
        }
        let header = |what: u32| -> Option<String> {
            let mut buf = [0u16; 128];
            let mut size = std::mem::size_of_val(&buf) as u32;
            (WinHttpQueryHeaders(request.0, what, std::ptr::null(), buf.as_mut_ptr() as *mut _, &mut size, std::ptr::null_mut()) != 0)
                .then(|| String::from_utf16_lossy(&buf[..size as usize / 2]))
        };
        let status = header(WINHTTP_QUERY_STATUS_CODE).and_then(|s| s.parse().ok()).ok_or("the server's answer made no sense")?;
        Ok(Answer {
            status,
            // "bytes 100-999/1000"
            from: header(WINHTTP_QUERY_CONTENT_RANGE).and_then(|s| s.strip_prefix("bytes ")?.split('-').next()?.parse().ok()),
            request,
            _connection: connection,
            _session: session,
        })
    }
}

impl Answer {
    /// The next bytes; 0 at the end.
    #[cfg(windows)]
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let mut n = 0u32;
        let ok = unsafe { WinHttpReadData(self.request.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut n) };
        if ok == 0 { Err(net_error()) } else { Ok(n as usize) }
    }

    /// All of it as text, for small answers.
    pub fn text(mut self) -> Result<String, String> {
        let mut out = vec![];
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let n = self.read(&mut buf)?;
            if n == 0 {
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            out.extend_from_slice(&buf[..n]);
            if out.len() > 32 << 20 {
                return Err("the answer was far too long".into());
            }
        }
    }
}

/// A file to download: where it is, what to call it, and what it must turn out to be.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Remote {
    pub url: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// How a download is doing, and the way to stop it. Shared between its thread and the window.
#[derive(Default)]
pub struct Ctl {
    pub stop: AtomicBool,
    pub done: AtomicU64,
    /// what it's doing when that isn't simply downloading
    pub note: std::sync::Mutex<String>,
}

impl Ctl {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn say(&self, s: &str) {
        *self.note.lock().unwrap_or_else(|e| e.into_inner()) = s.to_string();
    }

    pub fn said(&self) -> String {
        self.note.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Wait, unless it's stopped meanwhile.
    fn pause(&self, t: Duration) {
        let end = Instant::now() + t;
        while Instant::now() < end && !self.stopped() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// What a stopped download says: not an error to show.
pub const STOPPED: &str = "stopped";

/// Where a file waits until it's complete and checked.
pub fn part(dest: &Path) -> PathBuf {
    let mut p = dest.as_os_str().to_os_string();
    p.push(".part");
    PathBuf::from(p)
}

/// How much of a file is here already.
pub fn have(f: &Remote, dest: &Path) -> u64 {
    match std::fs::metadata(dest) {
        Ok(m) if m.len() == f.size => f.size,
        _ => std::fs::metadata(part(dest)).map(|m| m.len().min(f.size)).unwrap_or(0),
    }
}

/// Download `f` to `dest`: goes on where an earlier try stopped, tries again when the connection drops, and only gives
/// the file its name once its size and SHA-256 are right. `ctl.done` counts from `base`.
pub fn fetch(f: &Remote, dest: &Path, base: u64, ctl: &Ctl) -> Result<(), String> {
    fetch_with(f, dest, base, ctl, &[2, 4, 8, 15, 30, 60])
}

fn fetch_with(f: &Remote, dest: &Path, base: u64, ctl: &Ctl, waits: &[u64]) -> Result<(), String> {
    if std::fs::metadata(dest).map(|m| m.is_file() && m.len() == f.size).unwrap_or(false) {
        ctl.done.store(base + f.size, Ordering::Relaxed);
        return Ok(()); // it got its name after it was checked
    }
    if let Some(d) = dest.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("couldn't make {}: {e}", d.display()))?;
    }
    let path = part(dest);
    let disk = |e: std::io::Error| match e.raw_os_error() {
        #[cfg(unix)]
        Some(libc::ENOSPC | libc::EDQUOT) => "the disk is full".to_string(),
        #[cfg(windows)]
        Some(112) | Some(39) => "the disk is full".to_string(),
        _ => format!("couldn't write {}: {e}", path.display()),
    };
    let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(disk)?;
    if file.metadata().map_err(disk)?.len() > f.size {
        file.set_len(0).map_err(disk)?;
    }
    let mut buf = vec![0u8; 1 << 20];
    let mut hash = Sha256::new();
    let mut at = 0u64;
    if file.metadata().map_err(disk)?.len() > 0 {
        ctl.say("Checking what's already here");
        loop {
            if ctl.stopped() {
                return Err(STOPPED.into());
            }
            let n = file.read(&mut buf).map_err(disk)?;
            if n == 0 {
                break;
            }
            hash.add(&buf[..n]);
            at += n as u64;
            ctl.done.store(base + at, Ordering::Relaxed);
        }
        ctl.say("");
    }
    let mut failed = 0;
    while at < f.size {
        let before = at;
        let result = (|| -> Result<(), (bool, String)> {
            let mut a = get(&f.url, at).map_err(|e| (true, e))?;
            match a.status {
                206 if a.from == Some(at) => {}
                // the whole file again: this server can't go on from the middle
                200 => {
                    file.set_len(0).map_err(|e| (false, disk(e)))?;
                    hash = Sha256::new();
                    at = 0;
                }
                401 | 403 => return Err((false, "the site wants you to sign in or accept terms for this one".into())),
                404 | 410 => return Err((false, "the file isn't there any more".into())),
                429 | 500..=599 => return Err((true, format!("the server is busy ({})", a.status))),
                s => return Err((false, format!("the server answered {s}"))),
            }
            file.seek(SeekFrom::Start(at)).map_err(|e| (false, disk(e)))?;
            loop {
                if ctl.stopped() {
                    return Err((false, STOPPED.into()));
                }
                let n = a.read(&mut buf).map_err(|e| (true, e))?;
                if n == 0 {
                    return if at < f.size { Err((true, "the connection was lost".into())) } else { Ok(()) };
                }
                if at + n as u64 > f.size {
                    return Err((false, "the file is bigger than it should be".into()));
                }
                file.write_all(&buf[..n]).map_err(|e| (false, disk(e)))?;
                hash.add(&buf[..n]);
                at += n as u64;
                ctl.done.store(base + at, Ordering::Relaxed);
                if !ctl.said().is_empty() {
                    ctl.say("");
                }
            }
        })();
        match result {
            Ok(()) => {}
            Err((again, why)) => {
                failed = if at > before { 1 } else { failed + 1 };
                if !again || failed > waits.len() {
                    return Err(why);
                }
                crate::log(&format!("download of {}: {why}; trying again", f.name));
                ctl.say(&format!("Trying again: {why}"));
                ctl.pause(Duration::from_secs(waits[failed - 1]));
                if ctl.stopped() {
                    return Err(STOPPED.into());
                }
            }
        }
    }
    file.sync_all().map_err(disk)?;
    drop(file);
    if hash.hex() != f.sha256.to_ascii_lowercase() {
        let _ = std::fs::remove_file(&path);
        return Err(format!("{} didn't match its published checksum, so it was deleted. Try again", f.name));
    }
    let _ = std::fs::remove_file(dest); // a file of another size
    std::fs::rename(&path, dest).map_err(disk)
}

/// Free space on the disk `dir` is (or will be) on.
pub fn disk_free(dir: &Path) -> Option<u64> {
    let there = dir.ancestors().find(|d| d.is_dir())?;
    #[cfg(unix)]
    return crate::linux::net::disk_free(there);
    #[cfg(windows)]
    let mut free = 0u64;
    #[cfg(windows)]
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide(&there.display().to_string()).as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    #[cfg(windows)]
    (ok != 0).then_some(free)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::{Arc, Mutex};

    /// A little file server. `drop_after`: each answer breaks off after this many bytes. `ranges`: it can go on from
    /// the middle. Returns its address and the Range headers it was asked for.
    pub fn serve(data: Vec<u8>, drop_after: usize, ranges: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/f.bin", l.local_addr().unwrap().port());
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = asked.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                let mut range = String::new();
                for line in BufReader::new(s.try_clone().unwrap()).lines() {
                    let line = line.unwrap_or_default();
                    if line.is_empty() {
                        break;
                    }
                    // (header names are in any case)
                    if let Some(r) = line.get(..7).filter(|h| h.eq_ignore_ascii_case("range: ")).map(|_| &line[7..]) {
                        range = r.to_string();
                    }
                }
                log.lock().unwrap().push(range.clone());
                let from: usize = range.trim_start_matches("bytes=").trim_end_matches('-').parse().unwrap_or(0);
                let from = if ranges { from } else { 0 };
                let body = &data[from.min(data.len())..];
                let head = if from > 0 {
                    format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\n", data.len() - 1, data.len())
                } else {
                    "HTTP/1.1 200 OK\r\n".to_string()
                };
                let _ = s.write_all(format!("{head}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
                let _ = s.write_all(&body[..body.len().min(drop_after)]);
            }
        });
        (url, asked)
    }

    fn sha(d: &[u8]) -> String {
        let mut h = Sha256::new();
        h.add(d);
        h.hex()
    }

    fn setup(name: &str, n: usize) -> (PathBuf, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!("qt-net-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (dir.join("f.bin"), (0..n).map(|i| (i * 7 + i / 251) as u8).collect())
    }

    #[test]
    fn sha256_is_right() {
        assert_eq!(sha(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn only_https_and_this_pc() {
        assert_eq!(split("https://huggingface.co/a/b?x=1"), Some((true, "huggingface.co".into(), 443, "/a/b?x=1".into())));
        assert_eq!(split("http://127.0.0.1:81/x"), Some((false, "127.0.0.1".into(), 81, "/x".into())));
        for bad in ["http://huggingface.co/a", "ftp://x/y", "https://", "https://u:p@host/x", "http://127.0.0.1.evil.test/x"] {
            assert_eq!(split(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_dropped_connection_goes_on_where_it_stopped() {
        let (dest, data) = setup("drop", 3_000_000);
        let (url, asked) = serve(data.clone(), 1_200_000, true);
        let f = Remote { url, name: "f.bin".into(), size: data.len() as u64, sha256: sha(&data) };
        let ctl = Ctl::default();
        fetch_with(&f, &dest, 500, &ctl, &[0, 0, 0]).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert!(!part(&dest).exists());
        assert_eq!(ctl.done.load(Ordering::Relaxed), 3_000_500);
        let asked = asked.lock().unwrap().clone();
        assert!(asked.len() >= 3 && asked[0].is_empty() && asked[1..].iter().all(|r| r.starts_with("bytes=")), "{asked:?}");
        let _ = std::fs::remove_dir_all(dest.parent().unwrap());
    }

    #[test]
    fn an_earlier_part_is_used_and_checked() {
        let (dest, data) = setup("part", 400_000);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(part(&dest), &data[..150_000]).unwrap();
        let (url, asked) = serve(data.clone(), usize::MAX, true);
        let f = Remote { url: url.clone(), name: "f.bin".into(), size: data.len() as u64, sha256: sha(&data) };
        assert_eq!(have(&f, &dest), 150_000);
        fetch_with(&f, &dest, 0, &Ctl::default(), &[]).unwrap();
        assert_eq!(asked.lock().unwrap()[0], "bytes=150000-");
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        // a part with something else in it: caught by the checksum, and gone afterwards
        std::fs::remove_file(&dest).unwrap();
        std::fs::write(part(&dest), vec![9u8; 150_000]).unwrap();
        let e = fetch_with(&f, &dest, 0, &Ctl::default(), &[]).unwrap_err();
        assert!(e.contains("checksum") && !dest.exists() && !part(&dest).exists(), "{e}");
        let _ = std::fs::remove_dir_all(dest.parent().unwrap());
    }

    #[test]
    fn a_server_without_ranges_starts_over() {
        let (dest, data) = setup("norange", 300_000);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(part(&dest), &data[..100_000]).unwrap();
        let (url, _) = serve(data.clone(), usize::MAX, false);
        let f = Remote { url, name: "f.bin".into(), size: data.len() as u64, sha256: sha(&data) };
        fetch_with(&f, &dest, 0, &Ctl::default(), &[]).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        let _ = std::fs::remove_dir_all(dest.parent().unwrap());
    }

    #[test]
    fn stopping_keeps_the_part_and_a_dead_server_gives_up() {
        let (dest, data) = setup("stop", 300_000);
        let (url, _) = serve(data.clone(), 100_000, true);
        let f = Remote { url, name: "f.bin".into(), size: data.len() as u64, sha256: sha(&data) };
        let ctl = Ctl::default();
        ctl.stop.store(true, Ordering::Relaxed);
        assert_eq!(fetch_with(&f, &dest, 0, &ctl, &[0]).unwrap_err(), STOPPED);
        assert!(part(&dest).exists() && !dest.exists());
        let dead = Remote { url: "http://127.0.0.1:9/x".into(), ..f };
        assert_ne!(fetch_with(&dead, &dest, 0, &Ctl::default(), &[0]).unwrap_err(), STOPPED);
        let _ = std::fs::remove_dir_all(dest.parent().unwrap());
    }

    #[test]
    fn free_space_is_known_before_the_folder_exists() {
        assert!(disk_free(&std::env::temp_dir().join("not").join("there")).unwrap() > 0);
    }
}
