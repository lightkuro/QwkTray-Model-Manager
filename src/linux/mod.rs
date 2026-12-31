//! QwkTray on Linux. Everything that's particular to Linux is in this folder; the rest of `src` is shared with Windows.
//!
//! `main.rs` picks `win.rs`, `tray.rs`, `tempget.rs` and `cputemp.rs` from here instead of the Windows ones: they have
//! the same functions. The other files of this folder are used from `#[cfg(unix)]` lines in the shared files.

pub mod dirs;
pub mod dl;
pub mod keyring;
pub mod net;
pub mod proc;
pub mod sys;

/// Windows' `creation_flags`, so that the shared code can start programs the same way. What the tray starts gets a
/// process group of its own: Ctrl+C in a terminal the tray runs in doesn't reach it, and it can be ended as a whole.
pub trait CommandExt {
    fn creation_flags(&mut self, flags: u32) -> &mut Self;
}

impl CommandExt for std::process::Command {
    fn creation_flags(&mut self, _flags: u32) -> &mut Self {
        std::os::unix::process::CommandExt::process_group(self, 0)
    }
}

/// The local time now.
pub fn local_now() -> libc::tm {
    local_time(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0))
}

pub fn local_time(unix: i64) -> libc::tm {
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    let t = unix as libc::time_t;
    unsafe { libc::localtime_r(&t, &mut out) };
    out
}

/// A message for apps, which may be on other devices: files by their names, without the folders they're in. Only what
/// starts like a real folder counts, so addresses such as /v1/models stay.
pub fn without_folders(text: &str) -> String {
    const ROOTS: [&str; 10] = ["/home/", "/root/", "/mnt/", "/media/", "/opt/", "/usr/", "/tmp/", "/var/", "/run/", "/srv/"];
    let starts = |i: usize| {
        ROOTS.iter().any(|r| text[i..].starts_with(r)) && !text[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || "/.:_-".contains(c) && !text[..i].ends_with(": "))
    };
    let at: Vec<usize> = text.char_indices().filter(|(i, c)| *c == '/' && starts(*i)).map(|(i, _)| i).collect();
    let (mut out, mut done) = (String::new(), 0);
    for (n, &i) in at.iter().enumerate() {
        if i < done {
            continue;
        }
        let next = at.get(n + 1).copied().unwrap_or(text.len());
        let end = text[i..next].find([':', '\n', '"', '\'', '<', '>', '|']).map_or(next, |e| i + e);
        let last = text[i..end].rfind('/').map_or(i, |l| i + l);
        out += &text[done..i];
        done = last + 1;
    }
    out + &text[done..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_lose_their_folders() {
        for (text, want) in [
            ("/home/some one/my models/a b.gguf isn't there", "a b.gguf isn't there"),
            ("couldn't read /home/x/m/a.gguf: no such file", "couldn't read a.gguf: no such file"),
            ("see \"/mnt/big/llama.log\".\nmore", "see \"llama.log\".\nmore"),
            ("/home/a/b.gguf /home/c/d.gguf", "b.gguf d.gguf"),
            ("GET /v1/models and http://127.0.0.1:8090/v1/home/x", "GET /v1/models and http://127.0.0.1:8090/v1/home/x"),
            ("nothing here", "nothing here"),
        ] {
            assert_eq!(without_folders(text), want);
        }
    }
}
