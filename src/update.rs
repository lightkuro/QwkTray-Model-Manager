//! Settings › General › Updates. Goes online only when its button is clicked, and installs only what was signed with
//! the release key (installer\sign.ps1), so someone who gets into the GitHub account can't push a program out.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};

use serde::Deserialize;
#[cfg(windows)]
use windows_sys::Win32::Security::Cryptography::*;

use crate::net;
#[cfg(windows)]
use crate::win::wide;

const RELEASES: &str = "https://github.com/lightkuro/QwkTray-Model-Manager/releases";
/// The public half of the release key (installer\new-key.ps1): x then y on NIST P-256.
const KEY: [u8; 64] = [
    0x6f, 0x0e, 0x7e, 0x58, 0x21, 0xce, 0x85, 0xa1, 0xa2, 0x18, 0x3a, 0x88, 0x71, 0x89, 0x38, 0x13, 0xd9, 0xae, 0xbf, 0x45, 0x90, 0x0b, 0xe6, 0x80, 0xb1, 0x27, 0x1d, 0xbd, 0x41, 0xca, 0xdd, 0x72,
    0x44, 0x4b, 0xb4, 0x90, 0xea, 0xc1, 0x88, 0x48, 0x59, 0xfb, 0xd0, 0x82, 0xe7, 0xed, 0x68, 0xfb, 0x53, 0xe1, 0x9b, 0x03, 0x35, 0xe8, 0x78, 0x99, 0x5d, 0x4a, 0x00, 0x3c, 0x40, 0x8c, 0x72, 0x70,
];

/// A release's `latest.json`.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Manifest {
    pub version: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Default)]
struct State {
    busy: bool,
    line: String,
    /// a newer release, once a check found one
    offer: Option<Manifest>,
}

static STATE: Mutex<State> = Mutex::new(State { busy: false, line: String::new(), offer: None });

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// QwkChat's part in an update, from the copy beside the tray.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Chat {
    /// not here: whatever was chosen when it was installed
    Missing,
    /// the public one: replaced along with the tray
    Public,
    /// a build with modules of its own, which the public installer would take away: left as it is
    Own,
}

pub fn chat(exe: &Path) -> Chat {
    match exe.is_file() {
        false => Chat::Missing,
        true if own_build(exe) => Chat::Own,
        true => Chat::Public,
    }
}

#[cfg(windows)]
/// Does a program's version information name it a private build? (QwkChat's build.rs says so when it has any.)
fn own_build(exe: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    let file = wide(&exe.display().to_string());
    unsafe {
        let size = GetFileVersionInfoSizeW(file.as_ptr(), std::ptr::null_mut());
        // (in u32s: what's looked up in it has to be aligned)
        let mut data = vec![0u32; (size as usize).div_ceil(4)];
        if size == 0 || GetFileVersionInfoW(file.as_ptr(), 0, size, data.as_mut_ptr().cast()) == 0 {
            return false;
        }
        let look = |what: &str| {
            let (mut at, mut len) = (std::ptr::null_mut(), 0u32);
            (VerQueryValueW(data.as_ptr().cast(), wide(what).as_ptr(), &mut at, &mut len) != 0 && !at.is_null()).then_some((at.cast::<u16>().cast_const(), len as usize))
        };
        // the languages its texts are in, as pairs of (language, code page); the length is in bytes here, in letters below
        let Some((langs, len)) = look("\\VarFileInfo\\Translation") else { return false };
        std::slice::from_raw_parts(langs, len / 2).chunks_exact(2).any(|l| {
            look(&format!("\\StringFileInfo\\{:04x}{:04x}\\PrivateBuild", l[0], l[1]))
                .is_some_and(|(t, n)| !String::from_utf16_lossy(std::slice::from_raw_parts(t, n)).trim_matches(['\0', ' ']).is_empty())
        })
    }
}

/// (Programs for Linux have no version information to say so.)
#[cfg(unix)]
fn own_build(_exe: &Path) -> bool {
    false
}

#[cfg(unix)]
use crate::linux::net::signed;

/// What the installer is told to do. The parts are named each time, as it would otherwise repeat the last choice:
/// after an update of the tray alone, QwkChat would never be updated again.
pub fn setup_args(chat: Chat) -> Vec<&'static str> {
    let mut args = vec!["/SILENT", "/NORESTART"];
    match chat {
        Chat::Missing => {}
        Chat::Public => args.push("/COMPONENTS=tray,chat"),
        Chat::Own => args.push("/COMPONENTS=tray"),
    }
    args
}

/// Put there by the installer; a copy without it was put in place by hand.
fn installed() -> bool {
    std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("unins000.exe").is_file())).unwrap_or(false)
}

/// What the Settings card shows: its line, its button and whether that can be clicked.
pub fn card() -> (String, String, bool) {
    let s = state();
    let now = env!("CARGO_PKG_VERSION");
    let line = if s.line.is_empty() { format!("This is version {now}. Nothing is looked up until you click.") } else { s.line.clone() };
    let button = match &s.offer {
        Some(m) if installed() => format!("Update to {}", m.version),
        Some(_) => "Open download page".to_string(),
        _ => "Check for updates".to_string(),
    };
    (line, button, !s.busy)
}

/// Three numbers; anything else isn't a version.
fn version(v: &str) -> Option<[u32; 3]> {
    let mut parts = v.trim().split('.').map(|p| p.parse().ok());
    let out = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(out)
}

fn newer(offered: &str, current: &str) -> bool {
    matches!((version(offered), version(current)), (Some(o), Some(c)) if o > c)
}

#[cfg(windows)]
/// Whether `signature` (r then s) is the key's over `data`.
fn signed(data: &[u8], signature: &[u8], key: &[u8; 64]) -> bool {
    let mut hash = net::Sha256::new();
    hash.add(data);
    let Some(digest) = unhex(&hash.hex()) else { return false };
    let mut blob = Vec::with_capacity(72);
    blob.extend_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
    blob.extend_from_slice(&32u32.to_le_bytes());
    blob.extend_from_slice(key);
    unsafe {
        let mut handle: BCRYPT_KEY_HANDLE = std::ptr::null_mut();
        if BCryptImportKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, std::ptr::null_mut(), BCRYPT_ECCPUBLIC_BLOB, &mut handle, blob.as_ptr(), blob.len() as u32, 0) != 0 {
            return false;
        }
        let ok = BCryptVerifySignature(handle, std::ptr::null(), digest.as_ptr(), digest.len() as u32, signature.as_ptr(), signature.len() as u32, 0) == 0;
        BCryptDestroyKey(handle);
        ok
    }
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// The manifest, only if it's properly signed.
fn read(manifest: &str, signature: &str, key: &[u8; 64]) -> Result<Manifest, String> {
    let ok = unhex(signature).is_some_and(|s| signed(manifest.as_bytes(), &s, key));
    if !ok {
        return Err("The latest release isn't signed with this app's key, so it was left alone.".into());
    }
    serde_json::from_str(manifest).map_err(|_| "The latest release's details couldn't be read.".into())
}

fn text(url: &str) -> Result<String, String> {
    let answer = net::get(url, 0).map_err(|e| format!("Couldn't check: {e}"))?;
    match answer.status {
        200 => answer.text().map_err(|e| format!("Couldn't check: {e}")),
        404 => Err("No release to compare with yet.".into()),
        403 | 429 => Err("GitHub is limiting requests just now. Try again later.".into()),
        s => Err(format!("Couldn't check: GitHub answered {s}.")),
    }
}

/// Look up the latest release (on a thread of its own), then call `done`.
pub fn check(chat: PathBuf, done: impl FnOnce() + Send + 'static) {
    {
        let mut s = state();
        if s.busy {
            return;
        }
        *s = State { busy: true, line: "Checking…".into(), offer: None };
    }
    std::thread::spawn(move || {
        let found = text(&format!("{RELEASES}/latest/download/latest.json"))
            .and_then(|m| read(&m, &text(&format!("{RELEASES}/latest/download/latest.json.sig"))?, &KEY));
        let now = env!("CARGO_PKG_VERSION");
        let mut s = state();
        s.busy = false;
        match found {
            Ok(m) if newer(&m.version, now) => {
                s.line = if self::chat(&chat) == Chat::Own {
                    format!("Version {} is out. You have {now}. Your QwkChat has modules of its own, so it stays as it is.", m.version)
                } else {
                    format!("Version {} is out. You have {now}.", m.version)
                };
                s.offer = Some(m);
            }
            Ok(_) => s.line = format!("You have the latest version ({now})."),
            Err(why) => s.line = why,
        }
        drop(s);
        done();
    });
}

/// The button was clicked with a newer release on offer: what's left for the caller to do.
pub enum Click {
    Check,
    Page(String),
    Download(Manifest),
}

pub fn click() -> Click {
    let s = state();
    match &s.offer {
        Some(m) if installed() => Click::Download(m.clone()),
        Some(_) => Click::Page(format!("{RELEASES}/latest")),
        _ => Click::Check,
    }
}

pub fn say(line: &str) {
    let mut s = state();
    s.busy = false;
    s.line = line.to_string();
}

/// Fetch the installer (on a thread of its own), checked against the signed size and SHA-256, then call `done` with it.
pub fn download(m: Manifest, done: impl FnOnce(PathBuf) + Send + 'static, redraw: impl Fn() + Send + 'static) {
    {
        let mut s = state();
        if s.busy {
            return;
        }
        s.busy = true;
        s.line = format!("Downloading version {}…", m.version);
    }
    std::thread::spawn(move || {
        let dest = std::env::temp_dir().join(format!("QwkSetup-{}.exe", m.version));
        let file = net::Remote { url: m.url.clone(), name: "QwkSetup.exe".into(), size: m.size, sha256: m.sha256.clone() };
        let ctl = net::Ctl::default();
        ctl.stop.store(false, Ordering::Relaxed);
        // fetch keeps a file of the right size from an earlier try without looking inside it
        let _ = std::fs::remove_file(&dest);
        match net::fetch(&file, &dest, 0, &ctl) {
            Ok(()) => done(dest),
            Err(why) => {
                say(&format!("Couldn't download: {why}"));
                redraw();
            }
        }
    });
}

/// A running program's file can't be opened for writing.
pub fn in_use(exe: &Path) -> bool {
    exe.is_file() && std::fs::OpenOptions::new().write(true).open(exe).is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        assert!(newer("1.0.1", "1.0.0"));
        assert!(newer("1.10.0", "1.9.9"));
        assert!(!newer("1.0.0", "1.0.0"));
        assert!(!newer("0.9.0", "1.0.0"));
        assert!(!newer("2.0", "1.0.0"));
        assert!(!newer("9.9.9-beta", "1.0.0"));
    }

    #[cfg(windows)]
    #[test]
    fn a_private_build_is_told_from_a_public_one() {
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert_eq!(chat(&windows.join("no such program.exe")), Chat::Missing);
        assert_eq!(chat(&windows.join("explorer.exe")), Chat::Public);
        // (a file without version information)
        assert_eq!(chat(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))), Chat::Public);
        assert!(setup_args(Chat::Own).contains(&"/COMPONENTS=tray"));
        assert!(setup_args(Chat::Public).contains(&"/COMPONENTS=tray,chat"));
    }

    /// `QWK_CHAT_EXE=…\QwkChat.exe QWK_CHAT_IS=Own cargo test a_real_qwkchat -- --ignored`
    #[test]
    #[ignore]
    fn a_real_qwkchat() {
        let exe = PathBuf::from(std::env::var_os("QWK_CHAT_EXE").expect("QWK_CHAT_EXE"));
        assert_eq!(format!("{:?}", chat(&exe)), std::env::var("QWK_CHAT_IS").expect("QWK_CHAT_IS"));
    }

    /// Made with installer\sign.ps1 and a key thrown away afterwards, so the two sides can't drift apart.
    #[test]
    fn a_signed_manifest_is_read_and_a_changed_one_isnt() {
        let manifest = include_str!("../tests/release/latest.json");
        let signature = include_str!("../tests/release/latest.json.sig");
        let key: [u8; 64] = unhex(include_str!("../tests/release/key.hex")).unwrap().try_into().unwrap();
        assert_eq!(read(manifest, signature, &key).unwrap().version, "9.9.9");
        assert!(read(&manifest.replace("9.9.9", "9.9.8"), signature, &key).is_err());
        assert!(read(manifest, &signature.replace(&signature[..2], if &signature[..2] == "00" { "01" } else { "00" }), &key).is_err());
        assert!(read(manifest, signature, &KEY).is_err());
    }

    /// `QWK_RELEASE_DIR=target\installer cargo test a_release_folder -- --ignored`: will the app accept this release?
    #[test]
    #[ignore]
    fn a_release_folder_is_signed_with_the_apps_key() {
        let dir = PathBuf::from(std::env::var("QWK_RELEASE_DIR").expect("QWK_RELEASE_DIR"));
        let of = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        let m = read(&of("latest.json"), &of("latest.json.sig"), &KEY).unwrap();
        assert_eq!(std::fs::metadata(dir.join("QwkSetup.exe")).unwrap().len(), m.size);
        let mut hash = net::Sha256::new();
        hash.add(&std::fs::read(dir.join("QwkSetup.exe")).unwrap());
        assert_eq!(hash.hex(), m.sha256);
    }
}
