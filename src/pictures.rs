//! Pictures an app sends along to have changed ("images" in /v1/images/generations), for ComfyUI workflows that take
//! them. A workflow marks where they go with "{{image}}", and "{{image_2}}" to "{{image_4}}" for more.
//!
//! They're the user's own pictures: they go to ComfyUI's temporary folder under a made-up name, and are deleted as soon
//! as the job is over, however it ended. Neither they nor their names are logged.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::gateway::{lease_id, parse_response, remove_output, unbase64};

pub const MOST: usize = 4;
const MAX_BYTES: usize = 40 << 20;
const NAMES: [&str; MOST] = ["image", "image_2", "image_3", "image_4"];

/// The template name of picture `i` (from 0).
pub fn name(i: usize) -> &'static str {
    NAMES[i]
}

/// How many pictures a workflow takes: 0 when it draws from text only.
pub fn takes(workflow: &Value) -> usize {
    let nodes = || workflow.as_object().into_iter().flatten().filter(|(k, _)| *k != "_tray").map(|(_, n)| n);
    let marked = |i: usize| nodes().any(|n| holds(n, NAMES[i]));
    if !marked(0) {
        return 0;
    }
    (0..MOST).rev().find(|i| marked(*i)).unwrap_or(0) + 1
}

/// Is one of its values exactly "{{name}}"?
fn holds(v: &Value, name: &str) -> bool {
    match v {
        Value::String(s) => s.trim().strip_prefix("{{").and_then(|s| s.strip_suffix("}}")).is_some_and(|s| s.trim() == name),
        Value::Array(a) => a.iter().any(|x| holds(x, name)),
        Value::Object(o) => o.values().any(|x| holds(x, name)),
        _ => false,
    }
}

/// The pictures of a request: base64, or data: addresses. Empty when it has none.
pub fn sent(body: &Value) -> Result<Vec<Vec<u8>>, String> {
    let list = match &body["images"] {
        Value::Null => return Ok(vec![]),
        Value::Array(a) => a,
        _ => return Err("\"images\" is a list of pictures, each as base64 or a data: address".into()),
    };
    if list.len() > MOST {
        return Err(format!("at most {MOST} pictures at a time"));
    }
    list.iter()
        .enumerate()
        .map(|(i, p)| {
            let text = p.as_str().unwrap_or("");
            let data = if text.starts_with("data:") { text.split_once("base64,").map(|x| x.1).unwrap_or("") } else { text };
            // (checked first: base64 is lenient, and an address would turn into rubbish)
            let bytes = if data.contains("://") { vec![] } else { unbase64(data) };
            match kind(&bytes) {
                Some(_) if bytes.len() <= MAX_BYTES => Ok(bytes),
                Some(_) => Err(format!("picture {} is too big (at most {} MB)", i + 1, MAX_BYTES >> 20)),
                None => Err(format!("picture {} isn't a PNG, JPEG or WebP as base64 or a data: address", i + 1)),
            }
        })
        .collect()
}

/// A picture's file type, from its first bytes.
fn kind(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if b.starts_with(b"\xff\xd8\xff") {
        Some("jpg")
    } else if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        Some("webp")
    } else {
        None
    }
}

/// Take out what's there for pictures that weren't sent (`count` were): the nodes that would load them, the inputs linked
/// to those, and nodes that were only there to pass them on (a resize between a picture and the model).
pub fn drop_missing(workflow: &mut Value, count: usize) {
    let Some(nodes) = workflow.as_object_mut() else { return };
    let mut gone: Vec<String> = nodes.iter().filter(|(_, n)| (count..MOST).any(|i| holds(n, NAMES[i]))).map(|(k, _)| k.clone()).collect();
    while !gone.is_empty() {
        for g in &gone {
            nodes.remove(g);
        }
        let mut next = vec![];
        for (id, node) in nodes.iter_mut() {
            let Some(inputs) = node["inputs"].as_object_mut() else { continue };
            let before = inputs.len();
            inputs.retain(|_, v| !link(v).is_some_and(|to| gone.iter().any(|g| g == to)));
            if inputs.len() != before && !inputs.values().any(|v| link(v).is_some()) {
                next.push(id.clone());
            }
        }
        gone = next;
    }
}

/// The node an input is linked to: ["11", 0].
fn link(v: &Value) -> Option<&str> {
    match v.as_array()?.as_slice() {
        [Value::String(to), Value::Number(_)] => Some(to),
        _ => None,
    }
}

/// Pictures in ComfyUI's temporary folder, deleted when this goes.
pub struct Uploads {
    comfy: PathBuf,
    files: Vec<(String, String)>,
}

impl Uploads {
    pub fn send(port: u16, comfy: PathBuf, pictures: &[Vec<u8>]) -> Result<Uploads, String> {
        let mut up = Uploads { comfy, files: vec![] };
        let id = lease_id();
        for (i, p) in pictures.iter().enumerate() {
            let file = format!("tray-{id}-{i}.{}", kind(p).unwrap_or("png"));
            // known before it's sent: an upload that fails halfway is cleaned up too
            up.files.push((String::new(), file.clone()));
            let (code, out) = upload(port, &file, p).ok_or("ComfyUI didn't take the picture")?;
            let out: Value = serde_json::from_slice(&out).unwrap_or(Value::Null);
            let Some(name) = out["name"].as_str().filter(|_| code == 200) else {
                return Err(format!("ComfyUI didn't take the picture ({code})"));
            };
            up.files[i] = (out["subfolder"].as_str().unwrap_or("").into(), name.into());
        }
        Ok(up)
    }

    /// Picture `i` the way a Load Image node takes it.
    pub fn value(&self, i: usize) -> String {
        let (sub, file) = &self.files[i];
        if sub.is_empty() { format!("{file} [temp]") } else { format!("{sub}/{file} [temp]") }
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }
}

impl Drop for Uploads {
    fn drop(&mut self) {
        for (sub, file) in &self.files {
            remove_output(&self.comfy, "temp", sub, file);
        }
    }
}

fn upload(port: u16, file: &str, picture: &[u8]) -> Option<(u16, Vec<u8>)> {
    let mark = format!("tray{}", lease_id());
    let mut body = format!("--{mark}\r\nContent-Disposition: form-data; name=\"type\"\r\n\r\ntemp\r\n--{mark}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{file}\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
    body.extend_from_slice(picture);
    body.extend_from_slice(format!("\r\n--{mark}--\r\n").as_bytes());
    let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(3)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(60))).ok()?;
    let head = format!("POST /upload/image HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: multipart/form-data; boundary={mark}\r\nContent-Length: {}\r\n\r\n", body.len());
    s.write_all(head.as_bytes()).ok()?;
    s.write_all(&body).ok()?;
    let mut buf = vec![];
    s.read_to_end(&mut buf).ok()?;
    parse_response(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{base64, read_request};
    use serde_json::json;
    use std::io::BufReader;
    use std::net::TcpListener;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n--not a mark\r\n\r\nrest";

    fn edit() -> Value {
        json!({
            "_tray": { "label": "{{image}}" },
            "5": { "inputs": { "clip": ["3", 0], "prompt": "{{prompt}}", "images.image_1": ["10", 0], "images.image_2": ["12", 0], "images.image_3": ["13", 0] } },
            "10": { "inputs": { "image": "{{image}}" } },
            "11": { "inputs": { "image": "{{image_2}}" } },
            "12": { "inputs": { "image": ["11", 0], "megapixels": 1 } },
            "13": { "inputs": { "image": "{{image_3}}" } }
        })
    }

    #[test]
    fn a_workflow_says_how_many_pictures_it_takes() {
        assert_eq!(takes(&edit()), 3);
        assert_eq!(takes(&json!({ "_tray": { "label": "{{image}}" }, "1": { "inputs": { "text": "{{prompt}} {{image}}" } } })), 0);
    }

    #[test]
    fn what_a_missing_picture_was_for_goes_with_it() {
        let mut w = edit();
        drop_missing(&mut w, 1);
        assert_eq!(w["5"]["inputs"], json!({ "clip": ["3", 0], "prompt": "{{prompt}}", "images.image_1": ["10", 0] }));
        assert!(w.get("10").is_some() && w.get("11").is_none() && w.get("12").is_none() && w.get("13").is_none());
        let mut w = edit();
        drop_missing(&mut w, 3);
        assert_eq!(w, edit());
    }

    #[test]
    fn pictures_come_as_base64_or_data_addresses() {
        let b = base64(PNG);
        assert_eq!(sent(&json!({ "images": [b, format!("data:image/png;base64,{b}")] })), Ok(vec![PNG.to_vec(); 2]));
        assert_eq!(sent(&json!({})), Ok(vec![]));
        for bad in [json!("x"), json!(["http://a.test/x.png"]), json!([base64(b"text")]), json!([1]), json!([b, b, b, b, b])] {
            assert!(sent(&json!({ "images": bad })).is_err());
        }
    }

    #[test]
    fn an_upload_is_whole_and_gone_afterwards() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let dir = std::env::temp_dir().join(format!("tray-upload-{}", lease_id()));
        std::fs::create_dir_all(dir.join("temp")).unwrap();
        let to = dir.clone();
        let server = std::thread::spawn(move || {
            for n in 0..2 {
                let (mut c, _) = l.accept().unwrap();
                let r = read_request(&mut BufReader::new(c.try_clone().unwrap())).unwrap();
                assert!(r.body.windows(PNG.len()).any(|w| w == PNG));
                let text = String::from_utf8_lossy(&r.body).to_string();
                assert!(text.contains("name=\"type\"\r\n\r\ntemp\r\n"));
                let file = text.split("filename=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
                std::fs::write(to.join("temp").join(&file), PNG).unwrap();
                // the second one fails after it was written
                let out = json!({ "name": file, "subfolder": "", "type": "temp" }).to_string();
                write!(c, "HTTP/1.0 {} x\r\n\r\n{out}", if n == 0 { 200 } else { 500 }).unwrap();
            }
        });
        let left = || std::fs::read_dir(dir.join("temp")).unwrap().count();
        let up = Uploads::send(port, dir.clone(), &[PNG.to_vec()]).unwrap();
        assert!(up.value(0).ends_with(".png [temp]") && left() == 1);
        drop(up);
        assert_eq!(left(), 0);
        assert!(Uploads::send(port, dir.clone(), &[PNG.to_vec()]).is_err());
        assert_eq!(left(), 0);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
