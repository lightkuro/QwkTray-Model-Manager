//! The encrypted connection between two paired PCs (Settings › Multi-device).
//!
//! It's the Noise protocol (the `snow` library), pattern NNpsk0: both sides prove that they know the same secret, and
//! every connection gets keys of its own. The secret is 32 random bytes made while pairing; only for the pairing itself
//! is it the code the user types over (80 random bits, for ten minutes, used once). Someone without the secret gets no
//! answer at all.
//!
//! On the wire: "QWK1" and what the connection is for, then messages, each with its length in front (2 bytes). An empty
//! message ends one side's sending, so a connection that was cut is never taken for one that's finished.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

#[cfg(windows)]
use windows_sys::Win32::Security::Cryptography::*;

const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const TAG: usize = 16;
/// the most of what's sent that goes into one message
const PIECE: usize = 32 << 10;
const HELLO: [u8; 4] = *b"QWK1";
/// how long the other side may take to say who it is
const GREETING: Duration = Duration::from_secs(6);

pub type Secret = [u8; 32];

/// What a connection is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum For {
    Pairing,
    Work,
}

impl For {
    fn byte(self) -> u8 {
        match self {
            For::Pairing => b'P',
            For::Work => b'W',
        }
    }
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    #[cfg(unix)]
    let rc = if crate::linux::net::random(&mut b) { 0 } else { 1 };
    #[cfg(windows)]
    let rc = unsafe { BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), N as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    assert!(rc == 0, "the system gave no random numbers"); // never go on with a secret that isn't one
    b
}

// ---- the code -----------------------------------------------------------------------------------------------------

/// Letters and digits that don't look like each other (no I, L, O, U).
const LETTERS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A new pairing code: "7KQ2-M9XD-0RTV-C4HB".
pub fn new_code() -> String {
    let r = random::<16>();
    let mut out = String::new();
    for (i, b) in r.iter().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        out.push(LETTERS[(b & 31) as usize] as char);
    }
    out
}

/// The code as it was typed: any case, with or without dashes. None when it can't be one.
pub fn read_code(typed: &str) -> Option<String> {
    let code: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    (code.len() == 16 && code.bytes().all(|b| LETTERS.contains(&b))).then_some(code)
}

/// The secret a code stands for while pairing.
pub fn code_secret(code: &str) -> Option<Secret> {
    let code = read_code(code)?;
    let mut out = [0u8; 32];
    let text = format!("QwkTray pairing 1 {code}");
    #[cfg(unix)]
    let rc = {
        let hash = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
        out.copy_from_slice(hash.as_ref());
        0
    };
    #[cfg(windows)]
    let rc = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, std::ptr::null(), 0, text.as_ptr(), text.len() as u32, out.as_mut_ptr(), 32) };
    (rc == 0).then_some(out)
}

#[cfg(unix)]
pub use crate::linux::keyring::{seal, unseal};

// ---- keeping the secret -------------------------------------------------------------------------------------------

#[cfg(windows)]
/// Encrypt for this Windows user (DPAPI), so a copied settings folder doesn't let anyone in.
pub fn seal(data: &[u8]) -> Option<Vec<u8>> {
    dpapi(data, true)
}

#[cfg(windows)]
pub fn unseal(data: &[u8]) -> Option<Vec<u8>> {
    dpapi(data, false)
}

#[cfg(windows)]
fn dpapi(data: &[u8], seal: bool) -> Option<Vec<u8>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut out: CRYPT_INTEGER_BLOB = std::mem::zeroed();
        let ok = if seal {
            CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        if ok == 0 || out.pbData.is_null() {
            return None;
        }
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        windows_sys::Win32::Foundation::LocalFree(out.pbData as _);
        Some(v)
    }
}

// ---- the connection -----------------------------------------------------------------------------------------------

type Keys = Arc<snow::StatelessTransportState>;

/// What the other side sends.
pub struct Reader {
    sock: TcpStream,
    keys: Keys,
    n: u64,
    /// decrypted, not read yet
    have: Vec<u8>,
    at: usize,
    over: bool,
}

/// What goes to the other side.
pub struct Writer {
    sock: TcpStream,
    keys: Keys,
    n: u64,
}

fn send(s: &mut TcpStream, msg: &[u8]) -> io::Result<()> {
    let mut b = Vec::with_capacity(msg.len() + 2);
    b.extend((msg.len() as u16).to_be_bytes());
    b.extend_from_slice(msg);
    s.write_all(&b)
}

fn receive(s: &mut TcpStream, most: usize) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 2];
    s.read_exact(&mut len)?;
    let len = u16::from_be_bytes(len) as usize;
    if len > most {
        return Err(bad("message too large"));
    }
    let mut b = vec![0u8; len];
    s.read_exact(&mut b)?;
    Ok(b)
}

fn noise(what: For, secret: &Secret, first: bool) -> io::Result<snow::HandshakeState> {
    let e = |_| bad("couldn't set up the encryption");
    let prologue = [&HELLO[..], &[what.byte()]].concat();
    let b = snow::Builder::new(PATTERN.parse().map_err(e)?).prologue(&prologue).map_err(e)?.psk(0, secret).map_err(e)?;
    if first { b.build_initiator() } else { b.build_responder() }.map_err(e)
}

fn halves(sock: TcpStream, st: snow::HandshakeState) -> io::Result<(Reader, Writer)> {
    let keys = Arc::new(st.into_stateless_transport_mode().map_err(|_| bad("couldn't set up the encryption"))?);
    sock.set_read_timeout(None)?;
    let s2 = crate::sys::clone_private(&sock)?;
    Ok((Reader { sock, keys: keys.clone(), n: 0, have: vec![], at: 0, over: false }, Writer { sock: s2, keys, n: 0 }))
}

/// Connect to `at` with this secret. Err(PermissionDenied): it's there, but doesn't know the secret.
pub fn connect(at: SocketAddr, what: For, secret: &Secret, wait: Duration) -> io::Result<(Reader, Writer)> {
    let mut s = TcpStream::connect_timeout(&at, wait)?;
    crate::sys::keep_private(&s);
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(GREETING))?;
    let mut st = noise(what, secret, true)?;
    let mut msg = [0u8; 256];
    let n = st.write_message(&[], &mut msg).map_err(|_| bad("couldn't greet"))?;
    s.write_all(&[&HELLO[..], &[what.byte()]].concat())?;
    send(&mut s, &msg[..n])?;
    let stranger = || io::Error::new(io::ErrorKind::PermissionDenied, "it didn't accept the secret");
    let answer = receive(&mut s, 256).map_err(|e| if matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) { stranger() } else { e })?;
    let mut none = [0u8; 256];
    st.read_message(&answer, &mut none).map_err(|_| stranger())?;
    halves(s, st)
}

/// The other end of `connect`: `secret` gives what this side knows for that kind of connection (None: not now).
pub fn accept(mut s: TcpStream, secret: impl FnOnce(For) -> Option<Secret>) -> io::Result<(For, Reader, Writer)> {
    crate::sys::keep_private(&s);
    s.set_nonblocking(false)?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(GREETING))?;
    let mut hello = [0u8; 5];
    s.read_exact(&mut hello)?;
    let what = match hello[4] {
        b'P' => For::Pairing,
        b'W' => For::Work,
        _ => return Err(bad("not a QwkTray")),
    };
    if hello[..4] != HELLO {
        return Err(bad("not a QwkTray"));
    }
    let first = receive(&mut s, 256)?;
    let stranger = || io::Error::new(io::ErrorKind::PermissionDenied, "it doesn't know the secret");
    let mut st = noise(what, &secret(what).ok_or_else(stranger)?, false)?;
    let mut none = [0u8; 256];
    st.read_message(&first, &mut none).map_err(|_| stranger())?;
    let mut msg = [0u8; 256];
    let n = st.write_message(&[], &mut msg).map_err(|_| bad("couldn't greet"))?;
    send(&mut s, &msg[..n])?;
    let (r, w) = halves(s, st)?;
    Ok((what, r, w))
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.at == self.have.len() {
            if self.over {
                return Ok(0);
            }
            let msg = receive(&mut self.sock, PIECE + TAG)?;
            let mut plain = vec![0u8; msg.len()];
            let n = self.keys.read_message(self.n, &msg, &mut plain).map_err(|_| bad("a message was changed on the way"))?;
            self.n += 1;
            plain.truncate(n);
            (self.have, self.at) = (plain, 0);
            if n == 0 {
                self.over = true;
                return Ok(0);
            }
        }
        let n = out.len().min(self.have.len() - self.at);
        out[..n].copy_from_slice(&self.have[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Reader {
    pub fn socket(&self) -> &TcpStream {
        &self.sock
    }

    /// Nothing more to come from an answer that takes longer than this between two pieces.
    pub fn patience(&self, t: Option<Duration>) {
        let _ = self.sock.set_read_timeout(t);
    }

    /// Wait for the next message while `go_on` says so. False: stopped waiting, or the other side is gone.
    pub fn wait(&self, go_on: &dyn Fn() -> bool) -> bool {
        let mut b = [0u8; 1];
        let _ = self.sock.set_read_timeout(Some(Duration::from_millis(250)));
        let r = loop {
            match self.sock.peek(&mut b) {
                Ok(0) => break false,
                Ok(_) => break true,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if !go_on() {
                        break false;
                    }
                }
                Err(_) => break false,
            }
        };
        let _ = self.sock.set_read_timeout(None);
        r
    }

    /// One line of JSON (what the two trays tell each other).
    pub fn json(&mut self, most: usize) -> io::Result<serde_json::Value> {
        let mut line = vec![];
        let mut b = [0u8; 1];
        while self.read(&mut b)? == 1 && b[0] != b'\n' {
            line.push(b[0]);
            if line.len() > most {
                return Err(bad("too long"));
            }
        }
        serde_json::from_slice(&line).map_err(|_| bad("not JSON"))
    }
}

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let n = data.len().min(PIECE);
        self.message(&data[..n])?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Writer {
    fn message(&mut self, data: &[u8]) -> io::Result<()> {
        let mut msg = vec![0u8; data.len() + TAG];
        let n = self.keys.write_message(self.n, data, &mut msg).map_err(|_| bad("couldn't encrypt"))?;
        self.n += 1;
        send(&mut self.sock, &msg[..n])
    }

    pub fn json(&mut self, v: &serde_json::Value) -> io::Result<()> {
        self.write_all(format!("{v}\n").as_bytes())
    }

    /// "That was all."
    pub fn finish(&mut self) -> io::Result<()> {
        self.message(&[])
    }

    pub fn close(&self) {
        let _ = self.sock.shutdown(Shutdown::Both);
    }
}

/// Carry a plain connection on this PC over the encrypted one, both ways, until both sides are done or one is gone.
/// `r` may have been read from already. True: it ended properly.
pub fn carry(plain: TcpStream, mut r: Reader, mut w: Writer) -> bool {
    let (Ok(mut p_in), Ok(watch), Ok(cut)) = (crate::sys::clone_private(&plain), crate::sys::clone_private(&plain), crate::sys::clone_private(r.socket())) else { return false };
    let mut p_out = plain;
    let up = std::thread::spawn(move || {
        let ok = io::copy(&mut p_in, &mut w).is_ok() && w.finish().is_ok();
        if !ok {
            w.close(); // this side broke off: the other must notice, not wait for more
        }
        ok
    });
    // pieces go on as they come, so words appear one by one
    let mut buf = vec![0u8; PIECE];
    let ok = loop {
        match r.read(&mut buf) {
            Ok(0) => {
                let _ = p_out.shutdown(Shutdown::Write);
                break true;
            }
            Ok(n) => {
                if p_out.write_all(&buf[..n]).is_err() {
                    let _ = cut.shutdown(Shutdown::Both);
                    break false;
                }
            }
            Err(_) => {
                let _ = watch.shutdown(Shutdown::Both);
                break false;
            }
        }
    };
    up.join().unwrap_or(false) && ok
}

/// Two ends of a connection within this program.
pub fn pair() -> io::Result<(TcpStream, TcpStream)> {
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    crate::sys::keep_private(&l);
    let a = TcpStream::connect(l.local_addr()?)?;
    let me = a.local_addr()?;
    loop {
        let (b, from) = l.accept()?;
        // another program on this PC may have tried that port in between
        if from == me {
            for s in [&a, &b] {
                crate::sys::keep_private(s);
                s.set_nodelay(true)?;
            }
            return Ok((a, b));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn served(secret: Secret, f: impl FnOnce(io::Result<(For, Reader, Writer)>) + Send + 'static) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        std::thread::spawn(move || f(accept(l.accept().unwrap().0, |_| Some(secret))));
        at
    }

    const WAIT: Duration = Duration::from_secs(3);

    #[test]
    fn codes_are_read_as_people_type_them() {
        let c = new_code();
        assert_eq!((c.len(), c.matches('-').count()), (19, 3));
        assert_ne!(c, new_code());
        assert_eq!(code_secret(&c), code_secret(&format!("  {} ", c.to_lowercase().replace('-', " "))));
        assert_eq!(read_code("oiLo-0000-0000-0000").as_deref(), Some("0110000000000000"));
        assert!(read_code("7KQ2-M9XD").is_none() && read_code("").is_none() && read_code("7KQ2-M9XD-0RTV-C4H!").is_none());
        assert_ne!(code_secret("0000-0000-0000-0000"), code_secret("0000-0000-0000-0001"));
    }

    #[test]
    fn a_secret_is_kept_for_this_user() {
        let s = random::<32>();
        let kept = seal(&s).unwrap();
        assert!(!kept.windows(8).any(|w| s.windows(8).any(|x| x == w)));
        assert_eq!(unseal(&kept).unwrap(), s);
        assert!(unseal(b"something else").is_none());
    }

    #[test]
    fn both_ways_and_large() {
        let secret = random();
        let at = served(secret, |r| {
            let (what, mut r, mut w) = r.unwrap();
            assert_eq!(what, For::Work);
            let mut got = vec![];
            r.read_to_end(&mut got).unwrap();
            got.reverse();
            w.write_all(&got).unwrap();
            w.finish().unwrap();
        });
        let (mut r, mut w) = connect(at, For::Work, &secret, WAIT).unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        w.write_all(&data).unwrap();
        w.finish().unwrap();
        let mut back = vec![];
        r.read_to_end(&mut back).unwrap();
        back.reverse();
        assert!(back == data);
    }

    #[test]
    fn a_stranger_gets_nothing() {
        let at = served(random(), |r| assert_eq!(r.err().unwrap().kind(), io::ErrorKind::PermissionDenied));
        assert_eq!(connect(at, For::Work, &random(), WAIT).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        // the pairing code isn't good for work, even when it's the same secret
        let s = random();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        std::thread::spawn(move || accept(l.accept().unwrap().0, |f| (f == For::Pairing).then_some(s)).err().unwrap());
        assert!(connect(at, For::Work, &s, WAIT).is_err());
        // and something that doesn't speak this at all
        let at = served(random(), |r| assert_eq!(r.err().unwrap().kind(), io::ErrorKind::InvalidData));
        TcpStream::connect(at).unwrap().write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    }

    #[test]
    fn what_crosses_the_network_cant_be_read_and_a_cut_shows() {
        let secret = random();
        let at = served(secret, |r| {
            let (_, _r, mut w) = r.unwrap();
            w.write_all(b"half an ans").unwrap();
            w.close(); // no "that was all"
        });
        // someone in between, writing down everything
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let between = l.local_addr().unwrap();
        let tap = std::thread::spawn(move || {
            let (mut a, _) = l.accept().unwrap();
            let mut b = TcpStream::connect(at).unwrap();
            let (mut a2, mut b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
            let up = std::thread::spawn(move || {
                let mut all = vec![];
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = a.read(&mut buf) {
                    all.extend_from_slice(&buf[..n]);
                    if b.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                all
            });
            let mut all = vec![];
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = b2.read(&mut buf) {
                all.extend_from_slice(&buf[..n]);
                a2.write_all(&buf[..n]).unwrap();
            }
            let _ = a2.shutdown(Shutdown::Both);
            all.extend(up.join().unwrap());
            all
        });
        let (mut r, mut w) = connect(between, For::Work, &secret, WAIT).unwrap();
        let _ = w.write_all(b"my private question");
        let mut got = vec![];
        assert!(r.read_to_end(&mut got).is_err(), "cut off isn't finished");
        assert_eq!(got, b"half an ans");
        drop((r, w));
        let seen = tap.join().unwrap();
        for word in [&b"private"[..], b"question", b"half an"] {
            assert!(!seen.windows(word.len()).any(|x| x == word));
        }
    }

    #[test]
    fn a_plain_connection_is_carried_and_a_break_is_passed_on() {
        let secret = random();
        // answers in two pieces, then ends
        let at = served(secret, |r| {
            let (_, r, w) = r.unwrap();
            let (mut a, b) = pair().unwrap();
            let t = std::thread::spawn(move || carry(b, r, w));
            let mut q = vec![0u8; 4];
            a.read_exact(&mut q).unwrap();
            a.write_all(b"one ").unwrap();
            std::thread::sleep(Duration::from_millis(50));
            a.write_all(&q).unwrap();
            a.shutdown(Shutdown::Write).unwrap();
            t.join().unwrap();
        });
        let (r, w) = connect(at, For::Work, &secret, WAIT).unwrap();
        let (mut app, inner) = pair().unwrap();
        let t = std::thread::spawn(move || carry(inner, r, w));
        app.write_all(b"ping").unwrap();
        app.shutdown(Shutdown::Write).unwrap();
        let mut s = String::new();
        app.read_to_string(&mut s).unwrap();
        assert_eq!(s, "one ping");
        assert!(t.join().unwrap());
        // the app goes away in the middle: the other side notices
        let (tx, rx) = std::sync::mpsc::channel();
        let at = served(secret, move |r| {
            let (_, mut r, mut w) = r.unwrap();
            let mut b = [0u8; 4];
            r.read_exact(&mut b).unwrap();
            let t = std::time::Instant::now();
            while w.write_all(&[7u8; 1000]).is_ok() && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(5));
            }
            tx.send(t.elapsed()).unwrap();
        });
        let (r, w) = connect(at, For::Work, &secret, WAIT).unwrap();
        let (mut app, inner) = pair().unwrap();
        std::thread::spawn(move || carry(inner, r, w));
        app.write_all(b"ping").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        drop(app);
        assert!(rx.recv_timeout(Duration::from_secs(8)).unwrap() < Duration::from_secs(4));
    }
}
