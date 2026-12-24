//! Pictures being made: how far each is, and stopping one. The app that asks picks the job's id (X-Job header, or
//! "job" in the body), so it can follow or stop it from another connection while the request waits for its picture.
//! Only the app that started a job sees it. Never the prompt.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub struct Job {
    pub id: String,
    pub app: String,
    pub model: String,
    state: Mutex<(&'static str, Instant)>,
    step: AtomicU32,
    steps: AtomicU32,
    cancelled: AtomicBool,
    /// the newest picture of how it's coming along (type, bytes): only in memory, and gone once the job is over
    preview: Mutex<Option<(&'static str, Arc<Vec<u8>>)>>,
    previews: AtomicU32,
}

impl Job {
    pub fn new(id: String, app: &str, model: &str) -> Arc<Job> {
        Arc::new(Job {
            id,
            app: app.into(),
            model: model.into(),
            state: Mutex::new(("waiting", Instant::now())),
            step: AtomicU32::new(0),
            steps: AtomicU32::new(0),
            cancelled: AtomicBool::new(false),
            preview: Mutex::new(None),
            previews: AtomicU32::new(0),
        })
    }

    /// waiting (its turn, or its model loading) | drawing | done | failed | cancelled
    pub fn set(&self, state: &'static str) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = (state, Instant::now());
        if self.over() {
            *self.preview.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    pub fn show(&self, kind: &'static str, picture: Vec<u8>) {
        let mut p = self.preview.lock().unwrap_or_else(|e| e.into_inner());
        if !self.over() {
            *p = Some((kind, Arc::new(picture)));
            self.previews.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn preview(&self) -> Option<(&'static str, Arc<Vec<u8>>)> {
        self.preview.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn state(&self) -> (&'static str, Instant) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn over(&self) -> bool {
        matches!(self.state().0, "done" | "failed" | "cancelled")
    }
    pub fn at(&self, step: u32, steps: u32) {
        self.step.store(step, Ordering::Relaxed);
        self.steps.store(steps, Ordering::Relaxed);
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    pub fn json(&self) -> Value {
        let (step, steps) = (self.step.load(Ordering::Relaxed), self.steps.load(Ordering::Relaxed));
        let state = self.state().0;
        let progress = if state == "done" { 1.0 } else if steps > 0 { (step as f64 / steps as f64 * 100.0).round() / 100.0 } else { 0.0 };
        json!({ "job": self.id, "model": self.model, "state": state, "progress": progress, "step": step, "steps": steps, "previews": self.previews.load(Ordering::Relaxed) })
    }
}

/// A job id an app may choose: short, plain characters.
pub fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Listens to ComfyUI's messages for one client and reports sampling steps, until dropped.
pub struct Listener {
    conn: TcpStream,
}

impl Listener {
    pub fn open(port: u16, client: &str, job: Arc<Job>) -> Option<Listener> {
        let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(3)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
        write!(s, "GET /ws?clientId={client} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").ok()?;
        let mut r = BufReader::new(crate::sys::clone_private(&s).ok()?);
        let mut line = String::new();
        r.read_line(&mut line).ok()?;
        if !line.contains(" 101") {
            return None;
        }
        while line.trim() != "" {
            line.clear();
            r.read_line(&mut line).ok()?;
        }
        s.set_read_timeout(None).ok()?;
        std::thread::spawn(move || {
            while let Some((op, data)) = frame(&mut r) {
                if op == 8 {
                    break;
                }
                if op == 1 {
                    if let Some((v, m)) = steps(&data) {
                        job.at(v, m);
                    }
                } else if op == 2 {
                    if let Some((kind, picture)) = preview(data) {
                        job.show(kind, picture);
                    }
                }
            }
        });
        Some(Listener { conn: s })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.conn.shutdown(Shutdown::Both); // the reading thread ends with it
    }
}

/// One websocket frame from a server: (opcode, payload). Previews (binary) can be large, so there's a cap.
fn frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut h = [0u8; 2];
    r.read_exact(&mut h).ok()?;
    let mut len = (h[1] & 0x7f) as u64;
    if len == 126 {
        let mut b = [0u8; 2];
        r.read_exact(&mut b).ok()?;
        len = u16::from_be_bytes(b) as u64;
    } else if len == 127 {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).ok()?;
        len = u64::from_be_bytes(b);
    }
    if len > 64 << 20 {
        return None;
    }
    let mut data = vec![0u8; len as usize];
    r.read_exact(&mut data).ok()?;
    Some((h[0] & 0x0f, data))
}

/// The picture in ComfyUI's binary message: its kind (4 bytes), then a header, then a JPEG or PNG. Kind 1 has 4 bytes
/// of header; kind 4 has JSON, with its length first.
fn preview(mut data: Vec<u8>) -> Option<(&'static str, Vec<u8>)> {
    let int = |at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let start = match int(0)? {
        1 => 8,
        4 => (int(4)? as usize).checked_add(8)?,
        _ => return None,
    };
    if start >= data.len() {
        return None;
    }
    data.drain(..start);
    // by what it is, not by what the header says
    let kind = if data.starts_with(&[0xff, 0xd8, 0xff]) { "image/jpeg" } else if data.starts_with(b"\x89PNG") { "image/png" } else { return None };
    Some((kind, data))
}

/// (step, steps) from ComfyUI's "progress" message.
fn steps(data: &[u8]) -> Option<(u32, u32)> {
    let v: Value = serde_json::from_slice(data).ok()?;
    if v["type"] != "progress" {
        return None;
    }
    Some((v["data"]["value"].as_f64()? as u32, v["data"]["max"].as_f64()? as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_frames_of_every_length_and_only_progress_counts() {
        let msg = br#"{"type":"progress","data":{"value":7,"max":20,"prompt_id":"x"}}"#;
        let mut raw = vec![0x81, msg.len() as u8];
        raw.extend(msg);
        raw.extend([0x82, 126, 0x01, 0x00]); // a 256-byte preview
        raw.extend(vec![0u8; 256]);
        raw.extend([0x88, 0]);
        let mut r = &raw[..];
        let (op, d) = frame(&mut r).unwrap();
        assert_eq!((op, steps(&d)), (1, Some((7, 20))));
        assert_eq!(frame(&mut r).map(|f| (f.0, f.1.len())), Some((2, 256)));
        assert_eq!(frame(&mut r).map(|f| f.0), Some(8));
        assert!(frame(&mut r).is_none());
        assert_eq!(steps(br#"{"type":"status","data":{"value":1,"max":2}}"#), None);
    }

    #[test]
    fn previews_are_kept_only_while_drawing() {
        let jpg = [0xff, 0xd8, 0xff, 9, 9];
        let one = [&[0, 0, 0, 1, 0, 0, 0, 1][..], &jpg].concat();
        assert_eq!(preview(one.clone()), Some(("image/jpeg", jpg.to_vec())));
        let meta = br#"{"image_type":"image/png"}"#;
        let four = [&[0, 0, 0, 4, 0, 0, 0, meta.len() as u8][..], meta, b"\x89PNG123"].concat();
        assert_eq!(preview(four), Some(("image/png", b"\x89PNG123".to_vec())));
        for bad in [vec![], vec![0, 0, 0, 1], vec![0, 0, 0, 4, 0xff, 0xff, 0xff, 0xff, 1], vec![0, 0, 0, 3, 0, 0, 0, 1, b't'], [&[0, 0, 0, 1, 0, 0, 0, 1][..], b"<html>"].concat()] {
            assert_eq!(preview(bad), None);
        }
        let j = Job::new("p".into(), "Chat", "comfyui");
        assert!(j.preview().is_none());
        j.set("drawing");
        j.show("image/jpeg", vec![1]);
        j.show("image/jpeg", vec![2]);
        assert_eq!((j.preview().unwrap().1.to_vec(), j.json()["previews"].clone()), (vec![2], json!(2)));
        j.set("done");
        j.show("image/jpeg", vec![3]);
        assert!(j.preview().is_none(), "nothing is kept once it's over, not even a late one");
    }

    #[test]
    fn a_job_says_how_far_it_is_and_nothing_private() {
        let j = Job::new("abc".into(), "Chat", "comfyui");
        assert_eq!(j.json()["state"], "waiting");
        j.set("drawing");
        j.at(5, 20);
        assert_eq!(j.json(), json!({ "job": "abc", "model": "comfyui", "state": "drawing", "progress": 0.25, "step": 5, "steps": 20, "previews": 0 }));
        j.set("done");
        assert!(j.over() && j.json()["progress"] == 1.0);
        assert!(valid_id("a-B_9") && !valid_id("") && !valid_id("../x") && !valid_id(&"a".repeat(65)));
    }
}
