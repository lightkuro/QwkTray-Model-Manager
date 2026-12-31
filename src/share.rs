//! Sharing the model's API beyond this PC, both off unless turned on in Settings › Connections.
//!
//! - Tailnet: `tailscale serve --http=<port>` forwards the port to your Tailscale devices only. The traffic comes in through
//!   Tailscale itself, so Windows Firewall isn't involved, and nothing on the LAN can reach it.
//! - LAN: a small forwarder in the tray listens on this PC's network address (the one the default route uses) and passes
//!   connections from private addresses (192.168.x, 10.x, 172.16–31.x) on to 127.0.0.1.
//!
//! Strata and llama-server keep listening on 127.0.0.1 only either way, so nothing changes for apps on this PC.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use crate::win::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NO_WINDOW: u32 = 0x0800_0000;

pub fn tailscale_exe() -> Option<PathBuf> {
    let p = PathBuf::from(if cfg!(windows) { r"C:\Program Files\Tailscale\tailscale.exe" } else { "/usr/bin/tailscale" });
    if p.is_file() {
        return Some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(if cfg!(windows) { "tailscale.exe" } else { "tailscale" })).find(|p| p.is_file())
}

fn tailscale(args: &[&str]) -> Result<String, String> {
    let exe = tailscale_exe().ok_or("Tailscale isn't installed")?;
    let out = Command::new(exe).args(args).creation_flags(NO_WINDOW).output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    if out.status.success() {
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { text.trim().to_string() } else { err })
    }
}

/// The name last found by `tailnet_name`: with a server of one's own (Headscale) it doesn't end in .ts.net.
static NAME: Mutex<String> = Mutex::new(String::new());

/// Is this the name this PC has on the tailnet (in lower case)?
pub fn is_tailnet_name(name: &str) -> bool {
    !name.is_empty() && *NAME.lock().unwrap_or_else(|e| e.into_inner()) == name
}

/// This PC's name on the tailnet (e.g. my-pc.example.ts.net), when Tailscale is up.
pub fn tailnet_name() -> Option<String> {
    let text = tailscale(&["status", "--json"]).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    if v["BackendState"].as_str() != Some("Running") {
        return None;
    }
    let name = v["Self"]["DNSName"].as_str()?.trim_end_matches('.').to_string();
    *NAME.lock().unwrap_or_else(|e| e.into_inner()) = name.to_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

/// Forward `port` on the tailnet to 127.0.0.1:`port` (kept by Tailscale until turned off, also across restarts).
pub fn serve_on(port: u16) -> Result<(), String> {
    tailscale(&["serve", "--bg", &format!("--http={port}"), &format!("http://127.0.0.1:{port}")]).map(|_| ())
}

/// Stop forwarding `port` (only that entry: other `tailscale serve` settings stay).
pub fn serve_off(port: u16) -> Result<(), String> {
    match tailscale(&["serve", &format!("--http={port}"), "off"]) {
        Ok(_) => Ok(()),
        // already gone
        Err(e) if e.contains("not found") || e.contains("does not exist") || e.contains("no serve config") => Ok(()),
        Err(e) => Err(e),
    }
}

/// The same for a plain connection (multi-device sharing: link.rs has its own encryption, and isn't HTTP).
pub fn pass_on(port: u16) -> Result<(), String> {
    tailscale(&["serve", "--bg", &format!("--tcp={port}"), &format!("tcp://127.0.0.1:{port}")]).map(|_| ())
}

pub fn pass_off(port: u16) -> Result<(), String> {
    match tailscale(&["serve", &format!("--tcp={port}"), "off"]) {
        Ok(_) => Ok(()),
        Err(e) if e.contains("not found") || e.contains("does not exist") || e.contains("no serve config") => Ok(()),
        Err(e) => Err(e),
    }
}

/// The address this PC uses on the local network: the one the default route leaves from (no packet is sent).
/// None when that isn't a private LAN address (e.g. on a VPN or Tailscale exit node).
pub fn lan_ip() -> Option<Ipv4Addr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?; // TEST-NET-1: routing only
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if is_private(ip) => Some(ip),
        _ => None,
    }
}

/// 10/8, 172.16/12, 192.168/16 (not Tailscale's 100.64/10)
pub fn is_private(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168)
}

/// The LAN forwarder: listens on `ip:port` and hands each connection from a private (or this PC's own) address to 127.0.0.1:`target`.
/// Dropping it stops listening; connections already open finish on their own.
pub struct Lan {
    pub ip: Ipv4Addr,
    pub port: u16,
    stop: Arc<AtomicBool>,
}

impl Lan {
    pub fn start(ip: Ipv4Addr, port: u16, target: u16) -> io::Result<Lan> {
        let listener = TcpListener::bind(SocketAddr::from((ip, port)))?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, peer)) => {
                        let ok = match peer.ip() {
                            IpAddr::V4(p) => is_private(p) || p.is_loopback(),
                            IpAddr::V6(_) => false,
                        };
                        if ok {
                            std::thread::spawn(move || pipe(client, target));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
                    Err(_) => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        });
        Ok(Lan { ip, port, stop })
    }

    pub fn url(&self) -> String {
        format!("http://{}:{}/v1", self.ip, self.port)
    }
}

impl Drop for Lan {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn pipe(client: TcpStream, target: u16) {
    let _ = client.set_nonblocking(false);
    let Ok(server) = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], target)), Duration::from_secs(5)) else {
        let _ = client.shutdown(Shutdown::Both);
        return;
    };
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    let (Ok(mut c2), Ok(mut s2)) = (crate::sys::clone_private(&client), crate::sys::clone_private(&server)) else { return };
    let up = std::thread::spawn(move || {
        let mut c = client;
        let mut s = server;
        let _ = io::copy(&mut c, &mut s);
        let _ = s.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut s2, &mut c2);
    let _ = c2.shutdown(Shutdown::Write);
    let _ = up.join();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_tailnet_name_of_ones_own_is_known() {
        assert!(!is_tailnet_name("") && !is_tailnet_name("pc.vpn.example.com"));
        *NAME.lock().unwrap() = "pc.vpn.example.com".into();
        assert!(is_tailnet_name("pc.vpn.example.com") && !is_tailnet_name("evil.vpn.example.com") && !is_tailnet_name(""));
    }

    #[test]
    fn private_addresses_only() {
        assert!(is_private(Ipv4Addr::new(192, 168, 12, 139)));
        assert!(is_private(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(is_private(Ipv4Addr::new(172, 20, 1, 1)));
        assert!(!is_private(Ipv4Addr::new(100, 83, 126, 33)), "Tailscale isn't the LAN");
        assert!(!is_private(Ipv4Addr::new(8, 8, 8, 8)));
    }

    #[test]
    fn forwards_both_ways_and_stops() {
        // a stand-in server on loopback that answers "pong:" + what it got
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in server.incoming().flatten() {
                let mut c = c;
                let mut buf = [0u8; 4];
                c.read_exact(&mut buf).unwrap();
                c.write_all(b"pong:").unwrap();
                c.write_all(&buf).unwrap();
            }
        });
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let lan = Lan::start(Ipv4Addr::LOCALHOST, port, target).unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.write_all(b"ping").unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        let mut got = String::new();
        c.read_to_string(&mut got).unwrap();
        assert_eq!(got, "pong:ping");
        drop(lan);
        std::thread::sleep(Duration::from_millis(400));
        assert!(TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(500)).is_err(), "stopped listening");
    }
}
