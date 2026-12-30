//! What QwkTray and its CPU temperature helper (src/bin/qwktemp.rs) agree on: both include this file.

/// The helper's service, and the files it needs, each with its published SHA-256.
pub const SERVICE: &str = "QwkTemp";
pub const HELPER: &str = "QwkTemp.exe";
/// The folder it's installed in, under Program Files: only administrators can change what's there.
pub const FOLDER: &str = r"QwkTray\CPU temperature";

/// (the tray downloads it, the helper checks it again)
pub struct File {
    #[allow(dead_code)]
    pub url: &'static str,
    pub name: &'static str,
    #[allow(dead_code)]
    pub size: u64,
    pub sha256: &'static str,
}

/// PawnIO's own installer: the signed driver (GPL-2.0, https://pawnio.eu).
pub const DRIVER: File = File {
    url: "https://github.com/namazso/PawnIO.Setup/releases/download/2.2.0/PawnIO_setup.exe",
    name: "PawnIO_setup.exe",
    size: 3_410_960,
    sha256: "1f519a22e47187f70a1379a48ca604981c4fcf694f4e65b734aaa74a9fba3032",
};
/// Its signed modules: what the driver lets a program do, one per kind of processor (LGPL-2.1).
pub const MODULES: File = File {
    url: "https://github.com/namazso/PawnIO.Modules/releases/download/0.2.12/release_0_2_12.zip",
    name: "PawnIO_modules.zip",
    size: 83_556,
    sha256: "09698897ce19b92f1043a2e322cfcf0b1fe823e0b576971b178a65244fb0af9d",
};

/// Where the helper leaves the temperature. Everyone on this PC can read it, only the helper can write it.
pub const MAP: &str = r"Global\QwkTemp";
#[allow(dead_code)] // the helper's side
pub const MAP_SIZE: usize = 16;
/// QwkTray keeps this event open while it wants the temperature. The helper ends by itself once it's gone.
pub const WANTED: &str = r"Global\QwkTemp-wanted";
const MAGIC: u64 = u64::from_le_bytes(*b"QwkTemp1");
/// A reading older than this (ms) isn't shown.
const FRESH: u64 = 10_000;

/// The reading as the memory holds it: a mark, then the time (ms since Windows started) and the temperature
/// (thousandths of a °C) in one number, so it's never seen half written.
#[allow(dead_code)] // the helper's side
pub fn pack(celsius: f64, tick: u64) -> [u64; 2] {
    [MAGIC, tick << 20 | (celsius.clamp(0.0, 1000.0) * 1000.0) as u64]
}

#[allow(dead_code)] // the tray's side
pub fn unpack(m: &[u8], tick: u64) -> Option<f64> {
    let at = |i: usize| m.get(i..i + 8)?.try_into().ok().map(u64::from_le_bytes);
    let (magic, v) = (at(0)?, at(8)?);
    let fresh = tick.checked_sub(v >> 20).is_none_or(|age| age <= FRESH);
    (magic == MAGIC && v != 0 && fresh).then(|| (v & 0xF_FFFF) as f64 / 1000.0)
}

/// How an install ended (the helper's exit code), with what to tell the user.
pub const ENDS: [(i32, &str); 9] = [
    (0, ""),
    (10, "A downloaded file isn't the published one, so nothing was installed. Try again."),
    (11, "It needs administrator approval."),
    (12, "PawnIO's installer didn't finish."),
    (13, "PawnIO is installed but not running yet. Restart Windows, then press Get again."),
    (14, "PawnIO doesn't support this processor."),
    (15, "PawnIO runs, but gave no temperature for this processor."),
    (16, "Its files couldn't be written to Program Files."),
    (17, "Windows wouldn't set up the helper's service."),
];

#[allow(dead_code)]
pub fn end_text(code: i32) -> &'static str {
    ENDS.iter().find(|e| e.0 == code).map_or("It stopped unexpectedly.", |e| e.1)
}
