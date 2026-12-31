//! What net.rs takes from Windows elsewhere: HTTPS (rustls, with the system's certificates and proxy settings) and SHA-256.

use std::io::Read;
use std::time::Duration;

/// SHA-256 as the bytes come in.
pub struct Sha256(ring::digest::Context);

impl Sha256 {
    pub fn new() -> Self {
        Sha256(ring::digest::Context::new(&ring::digest::SHA256))
    }

    pub fn add(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn hex(self) -> String {
        self.0.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Whether `signature` (r then s) is the key's (x then y, on NIST P-256) over `data`.
pub fn signed(data: &[u8], signature: &[u8], key: &[u8; 64]) -> bool {
    let point = [&[4u8][..], key].concat(); // (4: both coordinates follow)
    ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, point).verify(data, signature).is_ok()
}

pub fn random(b: &mut [u8]) -> bool {
    use ring::rand::SecureRandom;
    ring::rand::SystemRandom::new().fill(b).is_ok()
}

/// An answer being read.
pub struct Answer {
    pub status: u16,
    /// a part of the file: where it starts
    pub from: Option<u64>,
    body: attohttpc::ResponseReader,
}

fn net_error(e: &attohttpc::Error) -> String {
    use attohttpc::ErrorKind;
    match e.kind() {
        ErrorKind::Io(e) => io_error(e),
        ErrorKind::Tls(_) => "a secure connection couldn't be made".into(),
        ErrorKind::ConnectError { .. } => "couldn't connect: the proxy refused".into(),
        _ => format!("network error ({e})"),
    }
}

fn io_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        TimedOut | WouldBlock => "the server took too long to answer".into(),
        ConnectionRefused | NetworkUnreachable | HostUnreachable | AddrNotAvailable => "couldn't connect: is this PC online?".into(),
        ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof => "the connection was lost".into(),
        _ if e.to_string().contains("lookup") => "the server's address wasn't found: is this PC online?".into(),
        _ if e.to_string().contains("certificate") => "a secure connection couldn't be made".into(),
        _ => format!("network error ({e})"),
    }
}

/// The certificate authorities this computer trusts, read once.
fn trusted() -> &'static [rustls_pki_types::CertificateDer<'static>] {
    static T: std::sync::OnceLock<Vec<rustls_pki_types::CertificateDer<'static>>> = std::sync::OnceLock::new();
    T.get_or_init(|| rustls_native_certs::load_native_certs().certs)
}

/// GET `url`, from byte `from` on. `allowed` says which addresses may be asked: each one it's sent on to has to be, too.
pub fn get(url: &str, from: u64, allowed: impl Fn(&str) -> bool) -> Result<Answer, String> {
    let mut url = url.to_string();
    for _ in 0..10 {
        if !allowed(&url) {
            return Err("that isn't an https address".into());
        }
        let mut r = attohttpc::get(&url)
            .follow_redirects(false)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .header("User-Agent", "QwkTray");
        for c in trusted() {
            r = r.add_root_certificate(c.clone());
        }
        if from > 0 {
            r = r.header("Range", format!("bytes={from}-"));
        }
        let (status, headers, body) = r.send().map_err(|e| net_error(&e))?.split();
        let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
        if let (301 | 302 | 303 | 307 | 308, Some(to)) = (status.as_u16(), header("location")) {
            url = match to.starts_with('/') {
                true => format!("{}{to}", url.splitn(4, '/').take(3).collect::<Vec<_>>().join("/")),
                false => to,
            };
            continue;
        }
        // "bytes 100-999/1000"
        let from = header("content-range").and_then(|s| s.strip_prefix("bytes ")?.split('-').next()?.parse().ok());
        return Ok(Answer { status: status.as_u16(), from, body });
    }
    Err("the server sent it around in circles".into())
}

impl Answer {
    /// The next bytes; 0 at the end.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.body.read(buf).map_err(|e| io_error(&e))
    }
}

/// Free space on the disk this existing folder is on.
pub fn disk_free(dir: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(path.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
}
